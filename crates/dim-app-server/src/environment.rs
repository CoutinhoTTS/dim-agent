use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dim_agent_capabilities::environment::{
    EnvManifestPlugin, EnvironmentManifest, MountTarget, SERVICE_FS_HOST, SERVICE_HOST_PLATFORM,
    parse_env_manifest_name, parse_env_service_name,
};
use dim_agent_capabilities::file_storage::FileStorage;
use dim_agent_capabilities::host_platform::HostPlatform;
use dim_agent_capabilities::methods::{
    Interruption, MethodCall, MethodDecl, RpcError, params, reply,
};
use dim_agent_runtime::Names;
use rutis::Ctx;
use rutis::host::diagnostics::{ServiceChange, ServiceChanged};
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, ErrorKind, Key, TypeKey};
use rutis_bridge::session::{HostDispatch, call_service, host_key};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::methods::ManagementMethods;
use crate::protocol::Empty;

const LIST_DESCRIBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvironmentError {
    #[error("environment {target} is not mounted")]
    TargetNotMounted { target: MountTarget },
    #[error("service {service} is not available on environment {target}")]
    ServiceUnavailable {
        target: MountTarget,
        service: String,
    },
    #[error("environment call {service}@{target}.{method} failed: {message}")]
    CallFailed {
        target: MountTarget,
        service: String,
        method: String,
        message: String,
    },
    #[error("timed out waiting for environment {target} to become ready")]
    Timeout { target: MountTarget },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSnapshot {
    pub target: MountTarget,
    pub online: bool,
    pub services: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<EnvironmentManifest>,
}

#[derive(Default)]
struct RegistryState {
    manifests: BTreeSet<MountTarget>,
    services: BTreeMap<MountTarget, BTreeSet<String>>,
}

pub struct ExecutionEnvironments {
    root: Ctx,
    state: Arc<Mutex<RegistryState>>,
    changed: Arc<Notify>,
}

impl ExecutionEnvironments {
    pub fn attach(ctx: &Ctx) -> rutis::Result<Arc<Self>> {
        let root = ctx.root_ctx();
        let state = Arc::new(Mutex::new(RegistryState::default()));
        let changed = Arc::new(Notify::new());

        let listener_state = state.clone();
        let listener_changed = changed.clone();
        let subscription = root.on::<ServiceChanged>(move |event: Arc<ServiceChanged>, _| {
            if event.scope.is_none()
                && let Some(name) = shared_host_name(&event.key)
            {
                let mut guard = listener_state.lock().unwrap();
                let updated = apply_service_change(&mut guard, name, event.change);
                drop(guard);
                if updated {
                    listener_changed.notify_waiters();
                }
            }
            async { Ok(None) }
        })?;

        {
            let mut guard = state.lock().unwrap();
            for binding in root.diagnostics().bindings {
                if binding.scope.is_none()
                    && !binding.removing
                    && let Some(name) = shared_host_name(&binding.key)
                {
                    apply_service_change(&mut guard, name, ServiceChange::Provided);
                }
            }
        }

        let subscription = Arc::new(Mutex::new(Some(subscription)));
        ctx.effect(move || {
            let subscription = subscription.clone();
            async move {
                let _ = subscription.lock().unwrap().take();
                Ok(())
            }
        })?;

        Ok(Arc::new(Self {
            root,
            state,
            changed,
        }))
    }

    pub fn targets(&self) -> Vec<MountTarget> {
        let guard = self.state.lock().unwrap();
        let mut all = guard.manifests.clone();
        all.extend(guard.services.keys().cloned());
        all.into_iter().collect()
    }

    pub fn has_target(&self, target: &MountTarget) -> bool {
        let guard = self.state.lock().unwrap();
        guard.manifests.contains(target) || guard.services.contains_key(target)
    }

    pub fn available_services(&self, target: &MountTarget) -> Vec<String> {
        let guard = self.state.lock().unwrap();
        guard
            .services
            .get(target)
            .map(|services| services.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn resolve(&self, target: &MountTarget, service: &str) -> Option<Arc<dyn HostDispatch>> {
        self.root
            .get_at::<dyn HostDispatch>(&host_key(&target.service_name(service)))
    }

    pub async fn describe(
        &self,
        target: &MountTarget,
    ) -> Result<EnvironmentManifest, EnvironmentError> {
        let name = target.manifest_name();
        if self
            .root
            .get_at::<dyn HostDispatch>(&host_key(&name))
            .is_none()
        {
            return Err(EnvironmentError::TargetNotMounted {
                target: target.clone(),
            });
        }
        call_service::<EnvironmentManifest>(&self.root, &name, "describe", ())
            .await
            .map_err(|error| EnvironmentError::CallFailed {
                target: target.clone(),
                service: "env".into(),
                method: "describe".into(),
                message: error.to_string(),
            })
    }

    pub async fn describe_with_timeout(
        &self,
        target: &MountTarget,
        timeout: Duration,
    ) -> Result<EnvironmentManifest, EnvironmentError> {
        tokio::time::timeout(timeout, self.describe(target))
            .await
            .map_err(|_| EnvironmentError::Timeout {
                target: target.clone(),
            })?
    }

    pub async fn list(&self) -> Vec<EnvironmentSnapshot> {
        self.list_with_timeout(LIST_DESCRIBE_TIMEOUT).await
    }

    pub async fn list_with_timeout(&self, describe_timeout: Duration) -> Vec<EnvironmentSnapshot> {
        let targets = self.targets();
        let futures = targets.into_iter().map(|target| async move {
            let services = self.available_services(&target);
            let manifest = self
                .describe_with_timeout(&target, describe_timeout)
                .await
                .ok();
            let online = manifest.is_some() || !services.is_empty();
            EnvironmentSnapshot {
                target,
                online,
                services,
                manifest,
            }
        });
        futures_util::future::join_all(futures).await
    }

    pub async fn call<R>(
        &self,
        target: &MountTarget,
        service: &str,
        method: &str,
        args: impl Serialize,
    ) -> Result<R, EnvironmentError>
    where
        R: serde::de::DeserializeOwned + Serialize,
    {
        let full_name = target.service_name(service);
        if self
            .root
            .get_at::<dyn HostDispatch>(&host_key(&full_name))
            .is_none()
        {
            return Err(if self.has_target(target) {
                EnvironmentError::ServiceUnavailable {
                    target: target.clone(),
                    service: service.to_owned(),
                }
            } else {
                EnvironmentError::TargetNotMounted {
                    target: target.clone(),
                }
            });
        }
        call_service(&self.root, &full_name, method, args)
            .await
            .map_err(|error| EnvironmentError::CallFailed {
                target: target.clone(),
                service: service.to_owned(),
                method: method.to_owned(),
                message: error.to_string(),
            })
    }

    pub async fn wait_target(
        &self,
        target: &MountTarget,
        required_services: &[&str],
        timeout: Duration,
    ) -> Result<EnvironmentSnapshot, EnvironmentError> {
        let Some(deadline) = tokio::time::Instant::now().checked_add(timeout) else {
            return Err(EnvironmentError::Timeout {
                target: target.clone(),
            });
        };
        loop {
            let notified = self.changed.notified();
            let ready = {
                let guard = self.state.lock().unwrap();
                let manifest_present = guard.manifests.contains(target);
                let services_present = required_services.iter().all(|service| {
                    guard
                        .services
                        .get(target)
                        .is_some_and(|set| set.contains(*service))
                });
                manifest_present && services_present
            };
            if ready {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(EnvironmentError::Timeout {
                        target: target.clone(),
                    });
                }
                let manifest = self.describe_with_timeout(target, remaining).await?;
                let services = self.available_services(target);
                return Ok(EnvironmentSnapshot {
                    target: target.clone(),
                    online: true,
                    services,
                    manifest: Some(manifest),
                });
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(EnvironmentError::Timeout {
                    target: target.clone(),
                });
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    pub async fn wait_removed(
        &self,
        target: &MountTarget,
        timeout: Duration,
    ) -> Result<(), EnvironmentError> {
        let Some(deadline) = tokio::time::Instant::now().checked_add(timeout) else {
            return Err(EnvironmentError::Timeout {
                target: target.clone(),
            });
        };
        loop {
            let notified = self.changed.notified();
            if !self.has_target(target) {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(EnvironmentError::Timeout {
                    target: target.clone(),
                });
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }
}

fn shared_host_name(key: &TypeKey) -> Option<&str> {
    let name = key.name()?;
    (key.instance_id().is_none() && host_key(name).erase() == *key).then_some(name)
}

fn apply_service_change(state: &mut RegistryState, name: &str, change: ServiceChange) -> bool {
    if let Some(target) = parse_env_manifest_name(name) {
        return match change {
            ServiceChange::Provided => state.manifests.insert(target),
            ServiceChange::Removed => state.manifests.remove(&target),
            _ => false,
        };
    }
    if let Some((service, target)) = parse_env_service_name(name) {
        return match change {
            ServiceChange::Provided => state
                .services
                .entry(target)
                .or_default()
                .insert(service.to_owned()),
            ServiceChange::Removed => {
                let removed = state
                    .services
                    .get_mut(&target)
                    .is_some_and(|services| services.remove(service));
                if state.services.get(&target).is_some_and(BTreeSet::is_empty) {
                    state.services.remove(&target);
                }
                removed
            }
            _ => false,
        };
    }
    false
}

#[derive(Serialize)]
struct EnvironmentsListReply {
    environments: Vec<EnvironmentSnapshot>,
}

pub struct ExecutionEnvironmentsPlugin {
    methods: Option<Key<ManagementMethods>>,
}

impl ExecutionEnvironmentsPlugin {
    pub fn new(names: &Names<'_>) -> rutis::Result<Self> {
        Ok(Self {
            methods: Some(names.key()?),
        })
    }

    pub fn standalone() -> Self {
        Self { methods: None }
    }
}

impl DynPlugin for ExecutionEnvironmentsPlugin {
    fn name(&self) -> &str {
        "ExecutionEnvironments"
    }

    fn injects(&self) -> Vec<TypeKey> {
        self.methods.iter().map(|key| key.erase()).collect()
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        Box::pin(async move {
            let environments = ExecutionEnvironments::attach(ctx)?;
            ctx.provide_as::<ExecutionEnvironments>(environments.clone())?;
            if let Some(methods_key) = &self.methods {
                let methods = ctx.require_at(methods_key)?;
                ManagementMethods::register_handler(
                    &methods,
                    ctx,
                    "environments",
                    vec![MethodDecl::new(
                        "environments.list",
                        false,
                        Interruption::Report,
                    )],
                    Arc::new(move |call, _, _| {
                        let MethodCall {
                            method,
                            params: value,
                            ..
                        } = call;
                        let environments = environments.clone();
                        Box::pin(async move {
                            match method.as_str() {
                                "environments.list" => {
                                    let _: Empty = params(value)?;
                                    let list = environments.list().await;
                                    reply(EnvironmentsListReply { environments: list })
                                }
                                other => Err(RpcError::invalid(format!(
                                    "unknown environments method: {other}"
                                ))),
                            }
                        })
                    }),
                )?;
            }
            Ok(Effect::Done)
        })
    }
}

pub struct LocalEnvironmentPlugin {
    platform: Key<HostPlatform>,
    files: Key<FileStorage>,
    roots: Vec<String>,
}

impl LocalEnvironmentPlugin {
    pub fn new(names: &Names<'_>, roots: Vec<String>) -> rutis::Result<Self> {
        Ok(Self {
            platform: names.key()?,
            files: names.key()?,
            roots,
        })
    }
}

impl DynPlugin for LocalEnvironmentPlugin {
    fn name(&self) -> &str {
        "LocalEnvironment"
    }

    fn injects(&self) -> Vec<TypeKey> {
        vec![self.platform.erase(), self.files.erase()]
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        let roots = self.roots.clone();
        Box::pin(async move {
            let platform = ctx.require_at(&self.platform)?;
            let _files = ctx.require_at(&self.files)?;
            let info = platform
                .info()
                .await
                .map_err(|error| rutis::Error::from(ErrorKind::PluginFailed(Box::new(error))))?;
            let manifest = EnvironmentManifest {
                target: MountTarget::Local.as_str().to_owned(),
                os: info.os,
                arch: info.arch,
                home: info.home,
                roots,
                services: vec![SERVICE_FS_HOST.into(), SERVICE_HOST_PLATFORM.into()],
            };
            let plugin = EnvManifestPlugin::new(MountTarget::Local, manifest);
            plugin.apply(ctx).await
        })
    }
}

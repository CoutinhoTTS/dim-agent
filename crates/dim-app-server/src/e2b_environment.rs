use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dim_agent_capabilities::environment::{
    MountTarget, MountTargetError, SERVICE_FS_HOST, SERVICE_HOST_PLATFORM,
};
use dim_agent_capabilities::methods::{
    Interruption, MethodCall, MethodDecl, RpcError, params, reply,
};
use dim_agent_runtime::Names;
use rutis::Ctx;
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, FiberState, FiberView, Key, TypeKey};
use rutis_link_e2b::{
    E2bError, E2bFileUpload, E2bLinkConfig, E2bLinkHandle, E2bLinkPlugin, E2bProcessSpec,
    E2bSandboxSpec,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::environment::{EnvironmentError, EnvironmentSnapshot, ExecutionEnvironments};
use crate::methods::ManagementMethods;
use crate::protocol::Empty;
use crate::sandbox_settings::{SandboxSettings, SandboxSettingsError};

const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(60);
const REMOVE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum E2bEnvironmentError {
    #[error("invalid environment target: {0}")]
    InvalidTarget(#[from] MountTargetError),
    #[error("environment {target} is already connected")]
    AlreadyConnected { target: MountTarget },
    #[error(transparent)]
    Settings(#[from] SandboxSettingsError),
    #[error("failed to read endpoint binary {path}: {source}")]
    EndpointBinary {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("e2b link error: {0}")]
    Link(#[from] E2bError),
    #[error("environment mount error: {0}")]
    Environment(#[from] EnvironmentError),
    #[error("e2b link plugin failed: {0}")]
    Runtime(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct E2bConnectRequest {
    pub name: String,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub remote_root: Option<String>,
    #[serde(default)]
    pub endpoint_binary: Option<String>,
    #[serde(default)]
    pub remote_binary_path: Option<String>,
    #[serde(default)]
    pub ready_timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct E2bDisconnectRequest {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct E2bEnvironmentStatus {
    pub target: MountTarget,
    pub sandbox_id: String,
    pub pid: Option<u32>,
    pub template: String,
    pub remote_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct E2bConnectReply {
    pub status: E2bEnvironmentStatus,
    pub environment: EnvironmentSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct E2bDisconnectReply {
    disconnected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct E2bStatusReply {
    environments: Vec<E2bEnvironmentStatus>,
}

struct ActiveE2bEnvironment {
    view: FiberView,
    handle: E2bLinkHandle,
    template: String,
    remote_root: String,
}

pub struct E2bEnvironments {
    root: Ctx,
    settings: Arc<SandboxSettings>,
    environments: Arc<ExecutionEnvironments>,
    active: Mutex<BTreeMap<MountTarget, ActiveE2bEnvironment>>,
}

impl E2bEnvironments {
    pub fn new(
        root: Ctx,
        settings: Arc<SandboxSettings>,
        environments: Arc<ExecutionEnvironments>,
    ) -> Self {
        Self {
            root,
            settings,
            environments,
            active: Mutex::new(BTreeMap::new()),
        }
    }

    pub async fn connect(
        &self,
        request: E2bConnectRequest,
    ) -> Result<E2bConnectReply, E2bEnvironmentError> {
        let target = MountTarget::remote(request.name)?;
        {
            let active = self.active.lock().await;
            if active.contains_key(&target) {
                return Err(E2bEnvironmentError::AlreadyConnected { target });
            }
        }

        let resolved = self.settings.resolve_e2b()?;
        let template = request.template.unwrap_or(resolved.template);
        let timeout = request
            .timeout_seconds
            .map(Duration::from_secs)
            .unwrap_or(resolved.timeout);
        let remote_root = request.remote_root.unwrap_or(resolved.remote_root);
        let remote_binary_path = request
            .remote_binary_path
            .unwrap_or(resolved.remote_binary_path);
        let endpoint_binary = request
            .endpoint_binary
            .map(PathBuf::from)
            .or(resolved.endpoint_binary);
        let ready_timeout = request
            .ready_timeout_seconds
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_READY_TIMEOUT);

        let mut uploads = Vec::new();
        if let Some(path) = endpoint_binary {
            let bytes = tokio::fs::read(&path).await.map_err(|source| {
                E2bEnvironmentError::EndpointBinary {
                    path: path.display().to_string(),
                    source,
                }
            })?;
            uploads.push(E2bFileUpload::new(remote_binary_path.clone(), bytes).executable(true));
        }

        let process = E2bProcessSpec::new(
            remote_binary_path,
            [
                "endpoint".to_owned(),
                "--stdio".to_owned(),
                "--name".to_owned(),
                target.as_str().to_owned(),
                "--root".to_owned(),
                remote_root.clone(),
                "--home".to_owned(),
                remote_root.clone(),
            ],
        );
        let mut link_config = E2bLinkConfig::new(resolved.endpoints, resolved.api_key, process);
        link_config.uploads = uploads;
        link_config.kill_on_close = true;
        link_config.sandbox = E2bSandboxSpec {
            template: template.clone(),
            timeout,
            renew_interval: resolved.renew_interval,
            renew_timeout: resolved.renew_timeout,
            ..E2bSandboxSpec::default()
        };

        let (plugin, handle) = E2bLinkPlugin::new(link_config)?;
        let view = self.root.plugin(plugin);
        if let Err(error) = wait_fiber_active(&view, ready_timeout).await {
            let _ = view.dispose().await;
            return Err(error);
        }

        let environment = match self
            .environments
            .wait_target(
                &target,
                &[SERVICE_FS_HOST, SERVICE_HOST_PLATFORM],
                ready_timeout,
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let _ = view.dispose().await;
                return Err(error.into());
            }
        };

        let sandbox_id = handle
            .sandbox_id()
            .await
            .ok_or_else(|| E2bEnvironmentError::Runtime("missing e2b sandbox id".into()))?;
        let pid = handle.pid().await;
        let status = E2bEnvironmentStatus {
            target: target.clone(),
            sandbox_id,
            pid,
            template: template.clone(),
            remote_root: remote_root.clone(),
        };

        let mut active = self.active.lock().await;
        if active.contains_key(&target) {
            drop(active);
            let _ = view.dispose().await;
            return Err(E2bEnvironmentError::AlreadyConnected { target });
        }
        active.insert(
            target,
            ActiveE2bEnvironment {
                view,
                handle,
                template,
                remote_root,
            },
        );

        Ok(E2bConnectReply {
            status,
            environment,
        })
    }

    pub async fn set_timeout(
        &self,
        target: &MountTarget,
        timeout: Duration,
    ) -> Result<(), E2bEnvironmentError> {
        let handle = self
            .active
            .lock()
            .await
            .get(target)
            .map(|entry| entry.handle.clone())
            .ok_or_else(|| {
                E2bEnvironmentError::Environment(EnvironmentError::TargetNotMounted {
                    target: target.clone(),
                })
            })?;
        handle.set_timeout(timeout).await?;
        Ok(())
    }

    pub async fn disconnect(&self, target: &MountTarget) -> Result<bool, E2bEnvironmentError> {
        let entry = self.active.lock().await.remove(target);
        let Some(entry) = entry else {
            return Ok(false);
        };
        let _ = entry.view.dispose().await;
        let _ = self
            .environments
            .wait_removed(target, REMOVE_WAIT_TIMEOUT)
            .await;
        Ok(true)
    }

    pub async fn status(&self) -> Vec<E2bEnvironmentStatus> {
        let entries: Vec<(MountTarget, E2bLinkHandle, String, String)> = self
            .active
            .lock()
            .await
            .iter()
            .map(|(target, entry)| {
                (
                    target.clone(),
                    entry.handle.clone(),
                    entry.template.clone(),
                    entry.remote_root.clone(),
                )
            })
            .collect();
        let mut list = Vec::with_capacity(entries.len());
        for (target, handle, template, remote_root) in entries {
            if let Some(sandbox_id) = handle.sandbox_id().await {
                list.push(E2bEnvironmentStatus {
                    target,
                    sandbox_id,
                    pid: handle.pid().await,
                    template,
                    remote_root,
                });
            }
        }
        list
    }

    pub async fn disconnect_all(&self) {
        let entries: Vec<ActiveE2bEnvironment> = {
            let mut active = self.active.lock().await;
            std::mem::take(&mut *active).into_values().collect()
        };
        for entry in entries {
            let _ = entry.view.dispose().await;
        }
    }
}

pub struct E2bEnvironmentsPlugin {
    settings: Key<SandboxSettings>,
    environments: Key<ExecutionEnvironments>,
    methods: Key<ManagementMethods>,
}

impl E2bEnvironmentsPlugin {
    pub fn new(names: &Names<'_>) -> rutis::Result<Self> {
        Ok(Self {
            settings: names.key()?,
            environments: names.key()?,
            methods: names.key()?,
        })
    }
}

impl DynPlugin for E2bEnvironmentsPlugin {
    fn name(&self) -> &str {
        "E2bEnvironments"
    }

    fn injects(&self) -> Vec<TypeKey> {
        vec![
            self.settings.erase(),
            self.environments.erase(),
            self.methods.erase(),
        ]
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        Box::pin(async move {
            let settings = ctx.require_at(&self.settings)?;
            let environments = ctx.require_at(&self.environments)?;
            let methods = ctx.require_at(&self.methods)?;
            let manager = Arc::new(E2bEnvironments::new(ctx.root_ctx(), settings, environments));

            let cleanup_owner = manager.clone();
            ctx.effect(move || async move {
                cleanup_owner.disconnect_all().await;
                Ok(())
            })?;
            ctx.provide_as::<E2bEnvironments>(manager.clone())?;

            ManagementMethods::register_handler(
                &methods,
                ctx,
                "environments.e2b",
                vec![
                    MethodDecl::new("environments.e2b.connect", true, Interruption::Report),
                    MethodDecl::new("environments.e2b.disconnect", true, Interruption::Report),
                    MethodDecl::new("environments.e2b.status", false, Interruption::Report),
                ],
                Arc::new(move |call, _, _| {
                    let MethodCall {
                        method,
                        params: value,
                        ..
                    } = call;
                    let manager = manager.clone();
                    Box::pin(async move {
                        match method.as_str() {
                            "environments.e2b.connect" => {
                                let request: E2bConnectRequest = params(value)?;
                                let connected =
                                    manager.connect(request).await.map_err(map_rpc_error)?;
                                reply(connected)
                            }
                            "environments.e2b.disconnect" => {
                                let request: E2bDisconnectRequest = params(value)?;
                                let target = MountTarget::remote(request.name)
                                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                                let disconnected =
                                    manager.disconnect(&target).await.map_err(map_rpc_error)?;
                                reply(E2bDisconnectReply { disconnected })
                            }
                            "environments.e2b.status" => {
                                let _: Empty = params(value)?;
                                let environments = manager.status().await;
                                reply(E2bStatusReply { environments })
                            }
                            other => Err(RpcError::invalid(format!(
                                "unknown e2b environments method: {other}"
                            ))),
                        }
                    })
                }),
            )?;
            Ok(Effect::Done)
        })
    }
}

fn map_rpc_error(error: E2bEnvironmentError) -> RpcError {
    match error {
        E2bEnvironmentError::InvalidTarget(_) => RpcError::invalid(error.to_string()),
        E2bEnvironmentError::AlreadyConnected { .. } => {
            RpcError::app(-32000, "e2b_already_connected", error.to_string())
        }
        E2bEnvironmentError::Settings(_) => {
            RpcError::app(-32000, "e2b_settings_invalid", error.to_string())
        }
        E2bEnvironmentError::EndpointBinary { .. } => {
            RpcError::app(-32000, "e2b_binary_unreadable", error.to_string())
        }
        E2bEnvironmentError::Link(_) => RpcError::app(-32000, "e2b_link_failed", error.to_string()),
        E2bEnvironmentError::Environment(_) | E2bEnvironmentError::Runtime(_) => {
            RpcError::app(-32000, "e2b_environment_failed", error.to_string())
        }
    }
}

async fn wait_fiber_active(view: &FiberView, timeout: Duration) -> Result<(), E2bEnvironmentError> {
    let mut states = view.watch();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snapshot = states.borrow_and_update().clone();
        match snapshot.state {
            FiberState::Active => return Ok(()),
            FiberState::Failed => {
                let message = snapshot
                    .error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "e2b link failed".to_owned());
                return Err(E2bEnvironmentError::Runtime(message));
            }
            FiberState::Disposed => {
                return Err(E2bEnvironmentError::Runtime("e2b link disposed".into()));
            }
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(E2bEnvironmentError::Runtime(
                "timed out waiting for e2b link".into(),
            ));
        }
        tokio::select! {
            biased;
            changed = states.changed() => {
                if changed.is_err() {
                    return Err(E2bEnvironmentError::Runtime("e2b link watch closed".into()));
                }
            }
            _ = tokio::time::sleep(remaining) => {
                return Err(E2bEnvironmentError::Runtime(
                    "timed out waiting for e2b link".into(),
                ));
            }
        }
    }
}

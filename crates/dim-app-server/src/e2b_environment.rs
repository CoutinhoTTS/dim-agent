use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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
use tokio::sync::Notify;
use tokio_util::task::TaskTracker;

use crate::environment::{EnvironmentError, EnvironmentSnapshot, ExecutionEnvironments};
use crate::methods::ManagementMethods;
use crate::protocol::Empty;
use crate::sandbox_settings::{SandboxSettings, SandboxSettingsError};

const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_SANDBOX_TIMEOUT_SECONDS: u64 = 10;
const MAX_SANDBOX_TIMEOUT_SECONDS: u64 = 86400;
const MAX_READY_TIMEOUT_SECONDS: u64 = 3600;
const REMOVE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum E2bEnvironmentError {
    #[error("invalid environment target: {0}")]
    InvalidTarget(#[from] MountTargetError),
    #[error("invalid e2b connect argument: {0}")]
    InvalidArgument(String),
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

enum TargetSlot {
    Connecting {
        attempt: u64,
        view: Option<FiberView>,
        cleanup_done: Arc<Notify>,
    },
    Connected(ActiveE2bEnvironment),
    Cleaning {
        cleanup_done: Arc<Notify>,
    },
}

#[derive(Default)]
struct E2bManagerState {
    closing: bool,
    next_attempt: u64,
    slots: BTreeMap<MountTarget, TargetSlot>,
}

struct ConnectGuard {
    target: MountTarget,
    attempt: u64,
    committed: bool,
    state: Arc<Mutex<E2bManagerState>>,
    environments: Arc<ExecutionEnvironments>,
    cleanup_tasks: TaskTracker,
    runtime: tokio::runtime::Handle,
}

impl ConnectGuard {
    fn attach_view(&self, view: FiberView) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closing {
            return false;
        }
        match state.slots.get_mut(&self.target) {
            Some(TargetSlot::Connecting {
                attempt,
                view: slot_view,
                ..
            }) if *attempt == self.attempt => {
                *slot_view = Some(view);
                true
            }
            _ => false,
        }
    }

    fn commit(&mut self, entry: ActiveE2bEnvironment) -> Result<(), ActiveE2bEnvironment> {
        let mut state = self.state.lock().unwrap();
        if state.closing {
            return Err(entry);
        }
        let matches_attempt = matches!(
            state.slots.get(&self.target),
            Some(TargetSlot::Connecting { attempt, .. }) if *attempt == self.attempt
        );
        if !matches_attempt {
            return Err(entry);
        }
        if let Some(TargetSlot::Connecting { cleanup_done, .. }) = state
            .slots
            .insert(self.target.clone(), TargetSlot::Connected(entry))
        {
            cleanup_done.notify_waiters();
        }
        self.committed = true;
        Ok(())
    }

    async fn abort(mut self) {
        self.committed = true;
        let pending = {
            let mut state = self.state.lock().unwrap();
            match state.slots.get(&self.target) {
                Some(TargetSlot::Connecting { attempt, .. }) if *attempt == self.attempt => {
                    match state.slots.remove(&self.target) {
                        Some(TargetSlot::Connecting {
                            view: Some(view),
                            cleanup_done,
                            ..
                        }) => {
                            state.slots.insert(
                                self.target.clone(),
                                TargetSlot::Cleaning {
                                    cleanup_done: cleanup_done.clone(),
                                },
                            );
                            Some((view, cleanup_done))
                        }
                        Some(TargetSlot::Connecting {
                            view: None,
                            cleanup_done,
                            ..
                        }) => {
                            cleanup_done.notify_waiters();
                            None
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        if let Some((view, cleanup_done)) = pending {
            dispose_target(
                view,
                &self.target,
                &self.state,
                &self.environments,
                cleanup_done,
            )
            .await;
        }
    }
}

impl Drop for ConnectGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let pending = {
            let mut state = self.state.lock().unwrap();
            match state.slots.get(&self.target) {
                Some(TargetSlot::Connecting { attempt, .. }) if *attempt == self.attempt => {
                    match state.slots.remove(&self.target) {
                        Some(TargetSlot::Connecting {
                            view: Some(view),
                            cleanup_done,
                            ..
                        }) => {
                            state.slots.insert(
                                self.target.clone(),
                                TargetSlot::Cleaning {
                                    cleanup_done: cleanup_done.clone(),
                                },
                            );
                            Some((view, cleanup_done))
                        }
                        Some(TargetSlot::Connecting {
                            view: None,
                            cleanup_done,
                            ..
                        }) => {
                            cleanup_done.notify_waiters();
                            None
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        };
        if let Some((view, cleanup_done)) = pending {
            let target = self.target.clone();
            let state = self.state.clone();
            let environments = self.environments.clone();
            self.cleanup_tasks.spawn_on(
                async move {
                    dispose_target(view, &target, &state, &environments, cleanup_done).await;
                },
                &self.runtime,
            );
        }
    }
}

async fn dispose_target(
    view: FiberView,
    target: &MountTarget,
    state: &Mutex<E2bManagerState>,
    environments: &ExecutionEnvironments,
    cleanup_done: Arc<Notify>,
) {
    let _ = view.dispose().await;
    let _ = environments.wait_removed(target, REMOVE_WAIT_TIMEOUT).await;
    {
        let mut guard = state.lock().unwrap();
        if matches!(guard.slots.get(target), Some(TargetSlot::Cleaning { .. })) {
            guard.slots.remove(target);
        }
    }
    cleanup_done.notify_waiters();
}

pub struct E2bEnvironments {
    root: Ctx,
    settings: Arc<SandboxSettings>,
    environments: Arc<ExecutionEnvironments>,
    state: Arc<Mutex<E2bManagerState>>,
    cleanup_tasks: TaskTracker,
    runtime: tokio::runtime::Handle,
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
            state: Arc::new(Mutex::new(E2bManagerState::default())),
            cleanup_tasks: TaskTracker::new(),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    pub async fn connect(
        &self,
        request: E2bConnectRequest,
    ) -> Result<E2bConnectReply, E2bEnvironmentError> {
        let target = MountTarget::remote(request.name)?;
        let ready_timeout = match request.ready_timeout_seconds {
            Some(secs) if !(1..=MAX_READY_TIMEOUT_SECONDS).contains(&secs) => {
                return Err(E2bEnvironmentError::InvalidArgument(format!(
                    "readyTimeoutSeconds must be between 1 and {MAX_READY_TIMEOUT_SECONDS}"
                )));
            }
            Some(secs) => Duration::from_secs(secs),
            None => DEFAULT_READY_TIMEOUT,
        };
        let ready_deadline = tokio::time::Instant::now()
            .checked_add(ready_timeout)
            .ok_or_else(|| {
                E2bEnvironmentError::InvalidArgument(
                    "readyTimeoutSeconds exceeds representable time".into(),
                )
            })?;

        let resolved = self.settings.resolve_e2b()?;
        let template = request.template.unwrap_or(resolved.template);
        let timeout = match request.timeout_seconds {
            Some(secs)
                if !(MIN_SANDBOX_TIMEOUT_SECONDS..=MAX_SANDBOX_TIMEOUT_SECONDS).contains(&secs) =>
            {
                return Err(E2bEnvironmentError::InvalidArgument(format!(
                    "timeoutSeconds must be between {MIN_SANDBOX_TIMEOUT_SECONDS} and {MAX_SANDBOX_TIMEOUT_SECONDS}"
                )));
            }
            Some(secs) => Duration::from_secs(secs),
            None => resolved.timeout,
        };
        if let Some(interval) = resolved.renew_interval
            && interval >= timeout
        {
            return Err(E2bEnvironmentError::InvalidArgument(
                "timeoutSeconds must exceed renewIntervalSeconds when automatic renewal is enabled"
                    .into(),
            ));
        }

        let remote_root = request.remote_root.unwrap_or(resolved.remote_root);
        let remote_binary_path = request
            .remote_binary_path
            .unwrap_or(resolved.remote_binary_path);
        let endpoint_binary = request
            .endpoint_binary
            .map(PathBuf::from)
            .or(resolved.endpoint_binary);

        let mut guard = self.reserve_target(&target).await?;

        let mut uploads = Vec::new();
        if let Some(path) = endpoint_binary {
            let bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => bytes,
                Err(source) => {
                    guard.abort().await;
                    return Err(E2bEnvironmentError::EndpointBinary {
                        path: path.display().to_string(),
                        source,
                    });
                }
            };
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

        let (plugin, handle) = match E2bLinkPlugin::new(link_config) {
            Ok(pair) => pair,
            Err(error) => {
                guard.abort().await;
                return Err(error.into());
            }
        };
        let view = self.root.plugin(plugin);
        if !guard.attach_view(view.clone()) {
            let _ = view.dispose().await;
            return Err(E2bEnvironmentError::Runtime(
                "e2b connect was cancelled".into(),
            ));
        }

        if let Err(error) = wait_fiber_active(&view, &target, ready_deadline).await {
            guard.abort().await;
            return Err(error);
        }

        let remaining = ready_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            guard.abort().await;
            return Err(E2bEnvironmentError::Environment(
                EnvironmentError::Timeout { target },
            ));
        }
        let environment = match self
            .environments
            .wait_target(
                &target,
                &[SERVICE_FS_HOST, SERVICE_HOST_PLATFORM],
                remaining,
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                guard.abort().await;
                return Err(error.into());
            }
        };

        let Some(sandbox_id) = handle.sandbox_id().await else {
            guard.abort().await;
            return Err(E2bEnvironmentError::Runtime(
                "missing e2b sandbox id".into(),
            ));
        };
        let pid = handle.pid().await;
        let status = E2bEnvironmentStatus {
            target: target.clone(),
            sandbox_id,
            pid,
            template: template.clone(),
            remote_root: remote_root.clone(),
        };

        let entry = ActiveE2bEnvironment {
            view,
            handle,
            template,
            remote_root,
        };
        if let Err(entry) = guard.commit(entry) {
            let _ = entry.view.dispose().await;
            return Err(E2bEnvironmentError::Runtime(
                "e2b connect was cancelled".into(),
            ));
        }

        Ok(E2bConnectReply {
            status,
            environment,
        })
    }

    async fn reserve_target(
        &self,
        target: &MountTarget,
    ) -> Result<ConnectGuard, E2bEnvironmentError> {
        loop {
            let wait_cleanup = {
                let mut state = self.state.lock().unwrap();
                if state.closing {
                    return Err(E2bEnvironmentError::Runtime(
                        "e2b environment manager is closing".into(),
                    ));
                }
                match state.slots.get(target) {
                    Some(TargetSlot::Cleaning { cleanup_done }) => {
                        Some(cleanup_done.clone().notified_owned())
                    }
                    Some(TargetSlot::Connecting { .. } | TargetSlot::Connected(_)) => {
                        return Err(E2bEnvironmentError::AlreadyConnected {
                            target: target.clone(),
                        });
                    }
                    None => {
                        state.next_attempt += 1;
                        let attempt = state.next_attempt;
                        let cleanup_done = Arc::new(Notify::new());
                        state.slots.insert(
                            target.clone(),
                            TargetSlot::Connecting {
                                attempt,
                                view: None,
                                cleanup_done,
                            },
                        );
                        return Ok(ConnectGuard {
                            target: target.clone(),
                            attempt,
                            committed: false,
                            state: self.state.clone(),
                            environments: self.environments.clone(),
                            cleanup_tasks: self.cleanup_tasks.clone(),
                            runtime: self.runtime.clone(),
                        });
                    }
                }
            };
            if let Some(notified) = wait_cleanup {
                notified.await;
            }
        }
    }

    pub async fn set_timeout(
        &self,
        target: &MountTarget,
        timeout: Duration,
    ) -> Result<(), E2bEnvironmentError> {
        let handle = {
            let state = self.state.lock().unwrap();
            match state.slots.get(target) {
                Some(TargetSlot::Connected(entry)) => Some(entry.handle.clone()),
                _ => None,
            }
        }
        .ok_or_else(|| {
            E2bEnvironmentError::Environment(EnvironmentError::TargetNotMounted {
                target: target.clone(),
            })
        })?;
        handle.set_timeout(timeout).await?;
        Ok(())
    }

    pub async fn disconnect(&self, target: &MountTarget) -> Result<bool, E2bEnvironmentError> {
        let pending = {
            let mut state = self.state.lock().unwrap();
            match state.slots.remove(target) {
                Some(TargetSlot::Connected(entry)) => {
                    let cleanup_done = Arc::new(Notify::new());
                    state.slots.insert(
                        target.clone(),
                        TargetSlot::Cleaning {
                            cleanup_done: cleanup_done.clone(),
                        },
                    );
                    Some((entry.view, cleanup_done))
                }
                Some(TargetSlot::Connecting {
                    view: Some(view),
                    cleanup_done,
                    ..
                }) => {
                    state.slots.insert(
                        target.clone(),
                        TargetSlot::Cleaning {
                            cleanup_done: cleanup_done.clone(),
                        },
                    );
                    Some((view, cleanup_done))
                }
                Some(TargetSlot::Connecting {
                    view: None,
                    cleanup_done,
                    ..
                }) => {
                    cleanup_done.notify_waiters();
                    return Ok(true);
                }
                Some(TargetSlot::Cleaning { cleanup_done }) => {
                    state
                        .slots
                        .insert(target.clone(), TargetSlot::Cleaning { cleanup_done });
                    return Ok(false);
                }
                None => return Ok(false),
            }
        };
        if let Some((view, cleanup_done)) = pending {
            dispose_target(view, target, &self.state, &self.environments, cleanup_done).await;
        }
        Ok(true)
    }

    pub async fn status(&self) -> Vec<E2bEnvironmentStatus> {
        let entries: Vec<(MountTarget, E2bLinkHandle, String, String)> = {
            let state = self.state.lock().unwrap();
            state
                .slots
                .iter()
                .filter_map(|(target, slot)| match slot {
                    TargetSlot::Connected(entry) => Some((
                        target.clone(),
                        entry.handle.clone(),
                        entry.template.clone(),
                        entry.remote_root.clone(),
                    )),
                    TargetSlot::Connecting { .. } | TargetSlot::Cleaning { .. } => None,
                })
                .collect()
        };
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
        let pending: Vec<(MountTarget, FiberView, Arc<Notify>)> = {
            let mut state = self.state.lock().unwrap();
            state.closing = true;
            let slots = std::mem::take(&mut state.slots);
            let mut out = Vec::new();
            for (target, slot) in slots {
                match slot {
                    TargetSlot::Connected(entry) => {
                        out.push((target, entry.view, Arc::new(Notify::new())));
                    }
                    TargetSlot::Connecting {
                        view: Some(view),
                        cleanup_done,
                        ..
                    } => {
                        out.push((target, view, cleanup_done));
                    }
                    TargetSlot::Connecting {
                        view: None,
                        cleanup_done,
                        ..
                    }
                    | TargetSlot::Cleaning { cleanup_done } => {
                        cleanup_done.notify_waiters();
                    }
                }
            }
            out
        };
        for (_, view, cleanup_done) in pending {
            let _ = view.dispose().await;
            cleanup_done.notify_waiters();
        }
        self.cleanup_tasks.close();
        self.cleanup_tasks.wait().await;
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
        E2bEnvironmentError::InvalidTarget(_) | E2bEnvironmentError::InvalidArgument(_) => {
            RpcError::invalid(error.to_string())
        }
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

async fn wait_fiber_active(
    view: &FiberView,
    target: &MountTarget,
    deadline: tokio::time::Instant,
) -> Result<(), E2bEnvironmentError> {
    let mut states = view.watch();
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
            return Err(E2bEnvironmentError::Environment(
                EnvironmentError::Timeout {
                    target: target.clone(),
                },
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
                return Err(E2bEnvironmentError::Environment(
                    EnvironmentError::Timeout {
                        target: target.clone(),
                    },
                ));
            }
        }
    }
}

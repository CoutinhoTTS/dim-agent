use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dim_agent_capabilities::environment::{
    EnvManifestPlugin, EnvironmentManifest, MountTarget, MountTargetError, SERVICE_FS_HOST,
    SERVICE_HOST_PLATFORM,
};
use dim_agent_capabilities::file_storage::FileStoragePlugin;
use dim_agent_capabilities::host_platform::{HostPlatformPlugin, Os};
use rutis::Ctx;
use rutis::host::{CtxHost, FiberState, FiberView};
use rutis_bridge::channel::{Close, Closer, PeerId};
use rutis_bridge::{Channel, LocalId, Session, pipe};

const PLUGIN_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("invalid endpoint argument: {0}")]
    InvalidArgs(String),
    #[error("invalid endpoint name: {0}")]
    InvalidTarget(#[from] MountTargetError),
    #[error("invalid peer id: {0}")]
    InvalidPeerId(#[from] rutis_bridge::channel::InvalidPeerId),
    #[error("endpoint I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("endpoint runtime error: {0}")]
    Runtime(String),
}

#[derive(Debug, Clone)]
pub struct EndpointConfig {
    pub target: MountTarget,
    pub roots: Vec<PathBuf>,
    pub home: Option<PathBuf>,
}

impl EndpointConfig {
    pub fn remote(
        name: impl Into<String>,
        roots: Vec<PathBuf>,
        home: Option<PathBuf>,
    ) -> Result<Self, EndpointError> {
        let target = MountTarget::remote(name)?;
        if roots.is_empty() {
            return Err(EndpointError::InvalidArgs(
                "at least one --root directory is required".into(),
            ));
        }
        let mut canonical_roots = Vec::with_capacity(roots.len());
        for root in roots {
            canonical_roots.push(std::fs::canonicalize(&root)?);
        }
        let home = match home {
            Some(dir) => Some(std::fs::canonicalize(dir)?),
            None => None,
        };
        Ok(Self {
            target,
            roots: canonical_roots,
            home,
        })
    }

    pub fn peer_id(&self) -> Result<PeerId, EndpointError> {
        Ok(PeerId::new(self.target.as_str())?)
    }
}

pub struct MountedEndpoint {
    pub files: FiberView,
    pub platform: FiberView,
    pub manifest: FiberView,
}

impl MountedEndpoint {
    pub async fn dispose(self) {
        let _ = self.manifest.dispose().await;
        let _ = self.platform.dispose().await;
        let _ = self.files.dispose().await;
    }
}

pub async fn mount_endpoint_plugins(
    ctx: &Ctx,
    config: &EndpointConfig,
) -> Result<MountedEndpoint, EndpointError> {
    let files = ctx.plugin(FileStoragePlugin::for_target(
        config.roots.clone(),
        config.target.clone(),
    ));
    wait_fiber_active(&files, PLUGIN_WAIT_TIMEOUT).await?;

    let platform = ctx.plugin(HostPlatformPlugin::standalone(
        config.target.clone(),
        config.home.clone(),
    ));
    if let Err(error) = wait_fiber_active(&platform, PLUGIN_WAIT_TIMEOUT).await {
        let _ = files.dispose().await;
        return Err(error);
    }

    let resolved_home = config
        .home
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|| config.roots[0].clone());
    let manifest_data = EnvironmentManifest {
        target: config.target.as_str().to_owned(),
        os: Os::CURRENT,
        arch: std::env::consts::ARCH.to_owned(),
        home: resolved_home.to_string_lossy().into_owned(),
        roots: config
            .roots
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect(),
        services: vec![SERVICE_FS_HOST.into(), SERVICE_HOST_PLATFORM.into()],
    };
    let manifest = ctx.plugin(EnvManifestPlugin::new(config.target.clone(), manifest_data));
    if let Err(error) = wait_fiber_active(&manifest, PLUGIN_WAIT_TIMEOUT).await {
        let _ = platform.dispose().await;
        let _ = files.dispose().await;
        return Err(error);
    }

    Ok(MountedEndpoint {
        files,
        platform,
        manifest,
    })
}

pub async fn serve_channel(config: EndpointConfig, channel: Channel) -> Result<(), EndpointError> {
    let peer = config.peer_id()?;
    let root = Ctx::root().map_err(|error| EndpointError::Runtime(error.to_string()))?;
    root.provide(LocalId(peer))
        .map_err(|error| EndpointError::Runtime(error.to_string()))?;

    let mounted = mount_endpoint_plugins(&root, &config).await?;
    let session = root.plugin(Session::new(channel));

    let mut states = session.watch();
    loop {
        let snapshot = states.borrow_and_update().clone();
        if matches!(snapshot.state, FiberState::Failed | FiberState::Disposed) {
            break;
        }
        tokio::select! {
            biased;
            _ = shutdown_signal() => break,
            changed = states.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }

    let _ = session.dispose().await;
    mounted.dispose().await;
    let _ = root.dispose_self();
    Ok(())
}

pub fn run_cli(args: impl IntoIterator<Item = String>) -> Result<(), EndpointError> {
    let parsed = parse_cli_args(args)?;
    let channel = open_stdio_channel()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve_channel(parsed, channel))
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<EndpointConfig, EndpointError> {
    let mut stdio = false;
    let mut name: Option<String> = None;
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut home: Option<PathBuf> = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--stdio" => stdio = true,
            "--name" => {
                let value = iter
                    .next()
                    .ok_or_else(|| EndpointError::InvalidArgs("missing value for --name".into()))?;
                name = Some(value);
            }
            "--root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| EndpointError::InvalidArgs("missing value for --root".into()))?;
                roots.push(PathBuf::from(value));
            }
            "--home" => {
                let value = iter
                    .next()
                    .ok_or_else(|| EndpointError::InvalidArgs("missing value for --home".into()))?;
                home = Some(PathBuf::from(value));
            }
            other => {
                return Err(EndpointError::InvalidArgs(format!(
                    "unknown endpoint option: {other}"
                )));
            }
        }
    }

    if !stdio {
        return Err(EndpointError::InvalidArgs(
            "specify --stdio transport mode".into(),
        ));
    }
    let name = name.ok_or_else(|| EndpointError::InvalidArgs("--name is required".into()))?;
    if roots.is_empty() {
        roots.push(std::env::current_dir()?);
    }
    EndpointConfig::remote(name, roots, home)
}

struct StdioCloser;
impl Closer for StdioCloser {
    fn close(&self, _: Close) {}
}

#[cfg(unix)]
fn open_stdio_channel() -> Result<Channel, EndpointError> {
    use std::os::fd::FromRawFd;

    // SAFETY: STDIN_FILENO is an open standard file descriptor inherited by the process.
    let dup_in = unsafe { libc::dup(libc::STDIN_FILENO) };
    if dup_in < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: STDOUT_FILENO is duplicated to a private descriptor for framed protocol output.
    let dup_out = unsafe { libc::dup(libc::STDOUT_FILENO) };
    if dup_out < 0 {
        // SAFETY: dup_in is an owned open file descriptor created above.
        unsafe { libc::close(dup_in) };
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: redirecting STDOUT_FILENO to STDERR_FILENO keeps incidental stdout output off the protocol stream.
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: dup_in and dup_out are owned open file descriptors created above.
        unsafe {
            libc::close(dup_in);
            libc::close(dup_out);
        }
        return Err(err.into());
    }
    // SAFETY: dup_in is a valid, uniquely owned open descriptor.
    let reader = unsafe { std::fs::File::from_raw_fd(dup_in) };
    // SAFETY: dup_out is a valid, uniquely owned open descriptor.
    let writer = unsafe { std::fs::File::from_raw_fd(dup_out) };
    Ok(pipe::framed(reader, writer, Arc::new(StdioCloser)))
}

#[cfg(not(unix))]
fn open_stdio_channel() -> Result<Channel, EndpointError> {
    Ok(pipe::framed(
        std::io::stdin(),
        std::io::stdout(),
        Arc::new(StdioCloser),
    ))
}

async fn wait_fiber_active(view: &FiberView, timeout: Duration) -> Result<(), EndpointError> {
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
                    .unwrap_or_else(|| "plugin failed".to_owned());
                return Err(EndpointError::Runtime(message));
            }
            FiberState::Disposed => {
                return Err(EndpointError::Runtime("plugin disposed".into()));
            }
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(EndpointError::Runtime(
                "timed out waiting for endpoint plugin".into(),
            ));
        }
        tokio::select! {
            biased;
            changed = states.changed() => {
                if changed.is_err() {
                    return Err(EndpointError::Runtime("plugin watch closed".into()));
                }
            }
            _ = tokio::time::sleep(remaining) => {
                return Err(EndpointError::Runtime(
                    "timed out waiting for endpoint plugin".into(),
                ));
            }
        }
    }
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            if let Some(stream) = sigterm.as_mut() {
                stream.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

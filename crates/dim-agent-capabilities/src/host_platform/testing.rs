//! Host facts a test or an evaluation fixes, without reading the process.
//!
//! A product host reads the process with [`HostPlatform::current`]; a test
//! states the facts it needs, including the shell, the execution switches and
//! the installed runtimes, so a flow can pin a platform without the machine it
//! runs on.
use super::*;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The process facts a test fixes.
pub struct HostFacts {
    pub home: PathBuf,
    pub os: Os,
    pub arch: String,
    pub timezone: Option<String>,
    pub env: Vec<(OsString, OsString)>,
    pub platform_roots: Vec<PathBuf>,
    pub shell: ShellStatus,
    pub execution: Option<ExecutionSettingsHost>,
    pub toolchain: Option<ToolchainSourceHost>,
}

impl Default for HostFacts {
    fn default() -> Self {
        Self {
            home: PathBuf::from("/tmp/dim-home"),
            os: Os::CURRENT,
            arch: "x64".into(),
            timezone: None,
            env: Vec::new(),
            platform_roots: Vec::new(),
            shell: ShellStatus::Unavailable {
                code: "no_shell",
                reason: "no shell in this fixture".into(),
            },
            execution: None,
            toolchain: None,
        }
    }
}

/// A platform with `home` and the rest of the facts at their defaults.
pub fn platform(home: impl Into<PathBuf>) -> HostPlatform {
    platform_with(HostFacts {
        home: home.into(),
        ..HostFacts::default()
    })
}

/// A platform with every fact the caller states.
pub fn platform_with(facts: HostFacts) -> HostPlatform {
    HostPlatform {
        home: facts.home,
        os: facts.os,
        arch: facts.arch,
        timezone: facts.timezone,
        env: facts.env,
        platform_roots: facts.platform_roots,
        commands: Arc::default(),
        command_shutdown: CancellationToken::new(),
        command_workers: tokio_util::task::TaskTracker::new(),
        stopping: Arc::default(),
        shell: Arc::new(Mutex::new(ResolvedShell {
            config: Ok(None),
            status: facts.shell,
        })),
        shell_file: None,
        execution: facts.execution.map(Arc::new),
        toolchain: facts.toolchain.map(Arc::new),
    }
}

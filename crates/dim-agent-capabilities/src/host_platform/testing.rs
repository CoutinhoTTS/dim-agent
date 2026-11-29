//! Host facts a test or an evaluation fixes, without reading the process.
//!
//! A product host reads the process with [`HostPlatform::current`]; a test
//! states the facts it needs, including the shell, the execution switches and
//! the installed runtimes, so a flow can pin a platform without the machine it
//! runs on.
use super::*;
use std::path::PathBuf;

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
    platform_with(HostFacts::default().with_home(home))
}

/// A platform with every fact the caller states.
pub fn platform_with(facts: HostFacts) -> HostPlatform {
    HostPlatform::from_facts(facts).expect("the fixture facts name a home")
}

/// A platform with this process's facts, for a flow that only states the
/// execution switches or the runtimes.
pub fn current(shell: ShellStatus) -> HostPlatform {
    platform_with(HostFacts::from_process(shell).expect("the process names a home"))
}

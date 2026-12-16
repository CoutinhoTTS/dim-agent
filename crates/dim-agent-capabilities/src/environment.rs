use std::sync::Arc;

use rutis::Ctx;
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, ErrorKind, Key};
use rutis_bridge::session::{HostDispatch, host_key, host_key_in};
use serde::{Deserialize, Serialize};

use crate::host_platform::Os;

pub const LOCAL_TARGET: &str = "local";
pub const SERVICE_FS_HOST: &str = "fsHost";
pub const SERVICE_HOST_PLATFORM: &str = "hostPlatform";
pub const ENV_MANIFEST_PREFIX: &str = "env@";
const MAX_TARGET_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MountTargetError {
    #[error("environment target must not be empty")]
    Empty,
    #[error("environment target {0:?} exceeds {MAX_TARGET_LEN} bytes")]
    TooLong(String),
    #[error("environment target {0:?} is reserved for the local environment")]
    ReservedLocal(String),
    #[error("invalid environment target {0:?}: use lowercase ASCII letters, digits, and `-`")]
    InvalidCharacters(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MountTarget {
    Local,
    Remote(String),
}

impl MountTarget {
    pub fn remote(id: impl Into<String>) -> Result<Self, MountTargetError> {
        let id = id.into();
        if id.is_empty() {
            return Err(MountTargetError::Empty);
        }
        if id.len() > MAX_TARGET_LEN {
            return Err(MountTargetError::TooLong(id));
        }
        if id == LOCAL_TARGET {
            return Err(MountTargetError::ReservedLocal(id));
        }
        if !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(MountTargetError::InvalidCharacters(id));
        }
        Ok(Self::Remote(id))
    }

    pub fn parse(raw: &str) -> Result<Self, MountTargetError> {
        if raw == LOCAL_TARGET {
            Ok(Self::Local)
        } else {
            Self::remote(raw)
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Local => LOCAL_TARGET,
            Self::Remote(id) => id.as_str(),
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    pub fn service_name(&self, canonical_service: &str) -> String {
        format!("{canonical_service}@{}", self.as_str())
    }

    pub fn manifest_name(&self) -> String {
        format!("{ENV_MANIFEST_PREFIX}{}", self.as_str())
    }
}

impl std::fmt::Display for MountTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for MountTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MountTarget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

pub fn parse_env_manifest_name(service_name: &str) -> Option<MountTarget> {
    let raw = service_name.strip_prefix(ENV_MANIFEST_PREFIX)?;
    MountTarget::parse(raw).ok()
}

pub fn parse_env_service_name(service_name: &str) -> Option<(&str, MountTarget)> {
    let (service, raw_target) = service_name.split_once('@')?;
    if service.is_empty() || service == "env" {
        return None;
    }
    let target = MountTarget::parse(raw_target).ok()?;
    Some((service, target))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentManifest {
    pub target: String,
    pub os: Os,
    pub arch: String,
    pub home: String,
    pub roots: Vec<String>,
    pub services: Vec<String>,
}

impl EnvironmentManifest {
    pub fn mount_target(&self) -> Result<MountTarget, MountTargetError> {
        MountTarget::parse(&self.target)
    }
}

const ENV_MANIFEST_INTERNAL_SERVICE: &str = "envManifest";

pub struct EnvManifestService {
    manifest: EnvironmentManifest,
}

#[rutis::service(name = "envManifest")]
impl EnvManifestService {
    pub fn describe(&self) -> EnvironmentManifest {
        self.manifest.clone()
    }
}

#[derive(Clone)]
pub struct EnvManifestPlugin {
    target: MountTarget,
    manifest: EnvironmentManifest,
}

impl EnvManifestPlugin {
    pub fn new(target: MountTarget, mut manifest: EnvironmentManifest) -> Self {
        manifest.target = target.as_str().to_owned();
        Self { target, manifest }
    }
}

impl DynPlugin for EnvManifestPlugin {
    fn name(&self) -> &str {
        "EnvManifest"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        let target = self.target.clone();
        let manifest = self.manifest.clone();
        Box::pin(async move {
            let service_name = target.manifest_name();
            let scope = ctx.instance();
            ctx.provide_at(
                Key::<EnvManifestService>::of().instance(scope),
                Arc::new(EnvManifestService { manifest }),
            )?;
            let dispatch = ctx
                .get_at::<dyn HostDispatch>(&host_key_in(ENV_MANIFEST_INTERNAL_SERVICE, scope))
                .ok_or_else(|| {
                    rutis::Error::from(ErrorKind::PluginFailed(Box::new(std::io::Error::other(
                        "envManifest service was not exposed",
                    ))))
                })?;
            ctx.provide_at(host_key(&service_name), dispatch)?;
            Ok(Effect::Done)
        })
    }
}

pub fn provide_targeted_marked_service<T: Send + Sync + 'static>(
    ctx: &Ctx,
    target: &MountTarget,
    canonical_name: &str,
    service: Arc<T>,
) -> rutis::Result<()> {
    let targeted_name = target.service_name(canonical_name);
    match target {
        MountTarget::Local => {
            ctx.provide_as::<T>(service)?;
            if let Some(dispatch) = ctx.get_at::<dyn HostDispatch>(&host_key(canonical_name)) {
                ctx.provide_at(host_key(&targeted_name), dispatch)?;
            }
        }
        MountTarget::Remote(_) => {
            let scope = ctx.instance();
            ctx.provide_at(Key::<T>::of().instance(scope), service)?;
            let dispatch = ctx
                .get_at::<dyn HostDispatch>(&host_key_in(canonical_name, scope))
                .ok_or_else(|| {
                    rutis::Error::from(ErrorKind::PluginFailed(Box::new(std::io::Error::other(
                        format!("marked service {canonical_name} was not exposed"),
                    ))))
                })?;
            ctx.provide_at(host_key(&targeted_name), dispatch)?;
        }
    }
    Ok(())
}

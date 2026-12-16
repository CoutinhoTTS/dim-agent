use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use http::Uri;
use rutis::host::{
    BoxFuture, CtxHost, DynPlugin, Effect, ErrorKind, FiberState, FiberView, Key, TypeKey,
};
use rutis::{Ctx, Error, Plugin};
use rutis_bridge::channel::{Channel, Close, PeerId};
use rutis_bridge::websocket::{
    self, Admitted, Credential, Limits, ListenerConfig, Refused, ServerTls, Trust, Upgrade,
};
use rutis_bridge::{LocalId, Session};
use sha2::Digest;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};

use crate::control::{ProcessActivity, is_ready};

const SESSION_START_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RECONNECT_BASE_DELAY: Duration = Duration::from_secs(1);
const DEFAULT_RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum LinkConfigError {
    #[error("link address {address:?} is invalid: {reason}")]
    InvalidAddress { address: String, reason: String },
    #[error("link path {path:?} must start with '/'")]
    InvalidPath { path: String },
    #[error("non-loopback link address {address:?} requires TLS")]
    TlsRequired { address: String },
    #[error("link credentials must not be empty")]
    MissingCredentials,
    #[error("bearer token must not be empty")]
    EmptyBearerToken,
    #[error("certificate fingerprint {fingerprint:?} must be 64 hex digits")]
    InvalidFingerprint { fingerprint: String },
    #[error("certificate fingerprint admission requires TLS client CA")]
    MissingClientCa,
    #[error("reconnect policy requires base_delay > 0 and max_delay >= base_delay")]
    InvalidReconnectPolicy,
    #[error("link limits are invalid: {reason}")]
    InvalidLimits { reason: String },
}

#[derive(Clone)]
pub enum AdmittedCredential {
    Bearer(String),
    CertificateFingerprint(String),
}

impl fmt::Debug for AdmittedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer([redacted])"),
            Self::CertificateFingerprint(fingerprint) => f
                .debug_tuple("CertificateFingerprint")
                .field(fingerprint)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ReconnectPolicy {
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay: DEFAULT_RECONNECT_BASE_DELAY,
            max_delay: DEFAULT_RECONNECT_MAX_DELAY,
        }
    }
}

#[derive(Clone)]
pub struct DialConfig {
    pub address: String,
    pub credential: Credential,
    pub trust: Trust,
    pub expected_peer: Option<PeerId>,
    pub reconnect: ReconnectPolicy,
}

#[derive(Clone)]
pub struct ListenConfig {
    pub bind: SocketAddr,
    pub path: String,
    pub tls: Option<ServerTls>,
    pub credentials: Vec<AdmittedCredential>,
}

#[derive(Clone)]
pub struct LinkConfig {
    mode: ValidatedMode,
    limits: Limits,
}

#[derive(Clone)]
enum ValidatedMode {
    Dial(DialConfig),
    Listen {
        bind: SocketAddr,
        path: String,
        tls: Option<ServerTls>,
        credentials: Vec<NormalizedCredential>,
    },
}

#[derive(Clone)]
enum NormalizedCredential {
    Bearer(String),
    CertificateFingerprint(String),
}

impl NormalizedCredential {
    fn matches(&self, upgrade: &Upgrade<'_>) -> bool {
        match self {
            Self::Bearer(expected) => upgrade.bearer.is_some_and(|presented| {
                eq_constant_time(presented.as_bytes(), expected.as_bytes())
            }),
            Self::CertificateFingerprint(expected) => upgrade.certificate.is_some_and(|der| {
                let presented = certificate_sha256_hex(der);
                eq_constant_time(presented.as_bytes(), expected.as_bytes())
            }),
        }
    }
}

impl LinkConfig {
    pub fn dial(config: DialConfig) -> Result<Self, LinkConfigError> {
        let uri =
            config
                .address
                .parse::<Uri>()
                .map_err(|error| LinkConfigError::InvalidAddress {
                    address: config.address.clone(),
                    reason: error.to_string(),
                })?;
        let secure = match uri.scheme_str() {
            Some("wss") => true,
            Some("ws") => false,
            _ => {
                return Err(LinkConfigError::InvalidAddress {
                    address: config.address,
                    reason: "scheme must be ws:// or wss://".to_owned(),
                });
            }
        };
        let host = uri.host().ok_or_else(|| LinkConfigError::InvalidAddress {
            address: config.address.clone(),
            reason: "address names no host".to_owned(),
        })?;
        if !secure
            && (!is_loopback_host(host)
                || matches!(config.credential, Credential::ClientCertificate { .. }))
        {
            return Err(LinkConfigError::TlsRequired {
                address: config.address,
            });
        }
        if let Credential::Bearer(token) = &config.credential
            && token.is_empty()
        {
            return Err(LinkConfigError::EmptyBearerToken);
        }
        if config.reconnect.base_delay.is_zero()
            || config.reconnect.max_delay < config.reconnect.base_delay
            || tokio::time::Instant::now()
                .checked_add(config.reconnect.max_delay)
                .is_none()
        {
            return Err(LinkConfigError::InvalidReconnectPolicy);
        }
        Ok(Self {
            mode: ValidatedMode::Dial(config),
            limits: Limits::default(),
        })
    }

    pub fn listen(config: ListenConfig) -> Result<Self, LinkConfigError> {
        if !config.path.starts_with('/') {
            return Err(LinkConfigError::InvalidPath { path: config.path });
        }
        if config.tls.is_none() && !config.bind.ip().is_loopback() {
            return Err(LinkConfigError::TlsRequired {
                address: config.bind.to_string(),
            });
        }
        if config.credentials.is_empty() {
            return Err(LinkConfigError::MissingCredentials);
        }
        let has_client_ca = config
            .tls
            .as_ref()
            .and_then(|tls| tls.client_ca_pem.as_ref())
            .is_some();
        let mut normalized = Vec::with_capacity(config.credentials.len());
        for credential in config.credentials {
            match credential {
                AdmittedCredential::Bearer(token) => {
                    if token.is_empty() {
                        return Err(LinkConfigError::EmptyBearerToken);
                    }
                    normalized.push(NormalizedCredential::Bearer(token));
                }
                AdmittedCredential::CertificateFingerprint(fingerprint) => {
                    if !has_client_ca {
                        return Err(LinkConfigError::MissingClientCa);
                    }
                    let hex = normalize_fingerprint(&fingerprint);
                    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        return Err(LinkConfigError::InvalidFingerprint { fingerprint });
                    }
                    normalized.push(NormalizedCredential::CertificateFingerprint(hex));
                }
            }
        }
        Ok(Self {
            mode: ValidatedMode::Listen {
                bind: config.bind,
                path: config.path,
                tls: config.tls,
                credentials: normalized,
            },
            limits: Limits::default(),
        })
    }

    pub fn with_limits(mut self, limits: Limits) -> Result<Self, LinkConfigError> {
        if limits.max_message == 0 {
            return Err(LinkConfigError::InvalidLimits {
                reason: "max_message must be positive".to_owned(),
            });
        }
        if limits.ping.is_zero() {
            return Err(LinkConfigError::InvalidLimits {
                reason: "ping interval must be positive".to_owned(),
            });
        }
        if limits.timeout <= limits.ping {
            return Err(LinkConfigError::InvalidLimits {
                reason: "timeout must exceed ping interval".to_owned(),
            });
        }
        self.limits = limits;
        Ok(self)
    }
}

pub fn certificate_sha256_hex(der: &[u8]) -> String {
    let digest = sha2::Sha256::digest(der);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn normalize_fingerprint(fingerprint: &str) -> String {
    fingerprint
        .strip_prefix("sha256:")
        .or_else(|| fingerprint.strip_prefix("SHA256:"))
        .unwrap_or(fingerprint)
        .replace(':', "")
        .to_ascii_lowercase()
}

fn is_loopback_host(host: &str) -> bool {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    stripped.eq_ignore_ascii_case("localhost")
        || stripped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn eq_constant_time(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

fn protocol() -> String {
    format!("rutis.{}", rutis_bridge::session::ENDPOINT_PROTOCOL)
}

fn failed(message: impl Into<String>) -> Error {
    Error::from(ErrorKind::PluginFailed(Box::new(std::io::Error::other(
        message.into(),
    ))))
}

struct ActivePeer {
    owner_id: u64,
    generation: u64,
    session: FiberView,
}

#[derive(Default)]
struct RegistryInner {
    closing: bool,
    next_owner_id: u64,
    next_generation: u64,
    active: HashMap<PeerId, ActivePeer>,
    peer_locks: HashMap<PeerId, Weak<AsyncMutex<()>>>,
}

#[derive(Default)]
pub struct LinkRegistry {
    inner: Mutex<RegistryInner>,
}

impl LinkRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self, peer: &PeerId) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .active
            .get(peer)
            .map(|active| active.generation)
    }

    pub fn connected_peers(&self) -> BTreeMap<PeerId, u64> {
        self.inner
            .lock()
            .unwrap()
            .active
            .iter()
            .map(|(peer, active)| (peer.clone(), active.generation))
            .collect()
    }

    fn allocate_owner(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        inner.next_owner_id += 1;
        inner.next_owner_id
    }

    fn peer_lock(&self, peer: &PeerId) -> Arc<AsyncMutex<()>> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(lock) = inner.peer_locks.get(peer).and_then(Weak::upgrade) {
            return lock;
        }
        inner.peer_locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(AsyncMutex::new(()));
        inner.peer_locks.insert(peer.clone(), Arc::downgrade(&lock));
        lock
    }

    fn take_active(&self, peer: &PeerId) -> Option<ActivePeer> {
        self.inner.lock().unwrap().active.remove(peer)
    }

    fn record_connected(&self, owner_id: u64, peer: PeerId, session: FiberView) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap();
        if inner.closing {
            return None;
        }
        inner.next_generation += 1;
        let generation = inner.next_generation;
        inner.active.insert(
            peer,
            ActivePeer {
                owner_id,
                generation,
                session,
            },
        );
        Some(generation)
    }

    fn remove_if_current(&self, peer: &PeerId, generation: u64) {
        let mut inner = self.inner.lock().unwrap();
        if inner
            .active
            .get(peer)
            .is_some_and(|active| active.generation == generation)
        {
            inner.active.remove(peer);
        }
    }

    fn generation_for_owner(&self, owner_id: u64, peer: &PeerId) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .active
            .get(peer)
            .filter(|active| active.owner_id == owner_id)
            .map(|active| active.generation)
    }

    fn connected_peers_for_owner(&self, owner_id: u64) -> BTreeMap<PeerId, u64> {
        self.inner
            .lock()
            .unwrap()
            .active
            .iter()
            .filter(|(_, active)| active.owner_id == owner_id)
            .map(|(peer, active)| (peer.clone(), active.generation))
            .collect()
    }

    async fn retire_peer_if_generation(&self, peer: &PeerId, generation: u64) {
        let peer_lock = self.peer_lock(peer);
        let _guard = peer_lock.lock().await;
        let session = {
            let mut inner = self.inner.lock().unwrap();
            if inner
                .active
                .get(peer)
                .is_some_and(|active| active.generation == generation)
            {
                inner.active.remove(peer).map(|active| active.session)
            } else {
                None
            }
        };
        if let Some(session) = session {
            let _ = session.dispose().await;
        }
    }

    async fn retire_owner(&self, owner_id: u64) {
        loop {
            let mut candidates: Vec<(PeerId, u64)> = {
                let inner = self.inner.lock().unwrap();
                inner
                    .active
                    .iter()
                    .filter(|(_, active)| active.owner_id == owner_id)
                    .map(|(peer, active)| (peer.clone(), active.generation))
                    .collect()
            };
            if candidates.is_empty() {
                return;
            }
            candidates.sort_by(|left, right| left.0.cmp(&right.0));
            for (peer, generation) in candidates {
                self.retire_peer_if_generation(&peer, generation).await;
            }
        }
    }

    async fn retire_all(&self) {
        let mut candidates: Vec<(PeerId, u64)> = {
            let mut inner = self.inner.lock().unwrap();
            inner.closing = true;
            inner
                .active
                .iter()
                .map(|(peer, active)| (peer.clone(), active.generation))
                .collect()
        };
        candidates.sort_by(|left, right| left.0.cmp(&right.0));
        for (peer, generation) in candidates {
            self.retire_peer_if_generation(&peer, generation).await;
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct LinkRegistryPlugin;

impl Plugin for LinkRegistryPlugin {
    type Deps = ();

    fn name(&self) -> &str {
        "WebSocketLinkRegistry"
    }

    async fn apply(&self, ctx: &Ctx, (): Self::Deps) -> rutis::Result {
        let registry = Arc::new(LinkRegistry::new());
        let cleanup_registry = registry.clone();
        ctx.effect(move || async move {
            cleanup_registry.retire_all().await;
            Ok(())
        })?;
        ctx.provide_as::<LinkRegistry>(registry)?;
        Ok(())
    }
}

#[derive(Default)]
struct InstanceInner {
    local_addr: Option<SocketAddr>,
    closing: bool,
    owner_id: Option<u64>,
    registry: Option<Arc<LinkRegistry>>,
}

#[derive(Default)]
struct LinkState {
    inner: Mutex<InstanceInner>,
}

impl LinkState {
    fn reset_for_apply(
        &self,
        registry: Arc<LinkRegistry>,
    ) -> (u64, Option<(u64, Arc<LinkRegistry>)>) {
        let mut inner = self.inner.lock().unwrap();
        inner.local_addr = None;
        inner.closing = false;
        let previous = inner.owner_id.zip(inner.registry.take());
        let owner_id = registry.allocate_owner();
        inner.owner_id = Some(owner_id);
        inner.registry = Some(registry);
        (owner_id, previous)
    }

    fn set_local_addr(&self, addr: SocketAddr) {
        self.inner.lock().unwrap().local_addr = Some(addr);
    }

    fn is_closing(&self) -> bool {
        self.inner.lock().unwrap().closing
    }

    fn begin_close(&self) -> Option<(u64, Arc<LinkRegistry>)> {
        let mut inner = self.inner.lock().unwrap();
        inner.closing = true;
        inner.local_addr = None;
        inner.owner_id.zip(inner.registry.clone())
    }
}

#[derive(Clone)]
pub struct LinkHandle {
    state: Arc<LinkState>,
}

impl LinkHandle {
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.state.inner.lock().unwrap().local_addr
    }

    pub fn generation(&self, peer: &PeerId) -> Option<u64> {
        let (owner_id, registry) = {
            let inner = self.state.inner.lock().unwrap();
            (inner.owner_id?, inner.registry.clone()?)
        };
        registry.generation_for_owner(owner_id, peer)
    }

    pub fn connected_peers(&self) -> BTreeMap<PeerId, u64> {
        let Some((owner_id, registry)) = ({
            let inner = self.state.inner.lock().unwrap();
            inner.owner_id.zip(inner.registry.clone())
        }) else {
            return BTreeMap::new();
        };
        registry.connected_peers_for_owner(owner_id)
    }
}

pub struct LinkPlugin {
    config: LinkConfig,
    state: Arc<LinkState>,
}

impl LinkPlugin {
    pub fn new(config: LinkConfig) -> Self {
        Self {
            config,
            state: Arc::new(LinkState::default()),
        }
    }

    pub fn handle(&self) -> LinkHandle {
        LinkHandle {
            state: self.state.clone(),
        }
    }
}

impl DynPlugin for LinkPlugin {
    fn name(&self) -> &str {
        "WebSocketLink"
    }

    fn injects(&self) -> Vec<TypeKey> {
        vec![
            Key::<LinkRegistry>::of().erase(),
            Key::<ProcessActivity>::of().erase(),
        ]
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        Box::pin(async move {
            if ctx.get::<LocalId>().is_none() {
                return Err(failed("the host provides no LocalId for its sessions"));
            }
            let registry = ctx.require::<LinkRegistry>()?;
            let activity = ctx.require::<ProcessActivity>()?;
            let (owner_id, previous) = self.state.reset_for_apply(registry.clone());
            if let Some((prev_owner, prev_registry)) = previous {
                prev_registry.retire_owner(prev_owner).await;
            }
            let stop = ctx.cancellation_token().child_token();
            let tracker = TaskTracker::new();
            let state = self.state.clone();
            match &self.config.mode {
                ValidatedMode::Dial(dial) => {
                    register_cleanup(ctx, stop.clone(), None, state.clone(), tracker.clone())?;
                    spawn_closing_watcher(&tracker, activity.clone(), stop.clone(), state.clone());
                    let driver_ctx = ctx.clone();
                    let dial = dial.clone();
                    let limits = self.config.limits.clone();
                    tracker.spawn(async move {
                        dial_loop(
                            driver_ctx, registry, owner_id, state, activity, dial, limits, stop,
                        )
                        .await;
                    });
                }
                ValidatedMode::Listen {
                    bind,
                    path,
                    tls,
                    credentials,
                } => {
                    let (sender, accepted) = mpsc::unbounded_channel::<Channel>();
                    let mut listener_config =
                        ListenerConfig::new(format!("websocket-link {bind}"), *bind)
                            .path(path.clone());
                    if let Some(tls) = tls.clone() {
                        listener_config = listener_config.tls(tls);
                    }
                    let admit_stop = stop.clone();
                    let admit_activity = activity.clone();
                    let admitted_credentials = credentials.clone();
                    let expected_protocol = protocol();
                    let admit: websocket::Admit = Arc::new(move |upgrade: Upgrade<'_>| {
                        if admit_stop.is_cancelled() || !is_ready(&admit_activity) {
                            return Err(Refused::Unavailable(
                                "the websocket link is not accepting connections".to_owned(),
                            ));
                        }
                        if !admitted_credentials
                            .iter()
                            .any(|expected| expected.matches(&upgrade))
                        {
                            return Err(Refused::Forbidden(
                                "the link credentials are not accepted".to_owned(),
                            ));
                        }
                        let sender = sender.clone();
                        Ok(Admitted {
                            protocol: expected_protocol.clone(),
                            deliver: Box::new(move |channel| {
                                let closer = channel.closer.clone();
                                if sender.send(channel).is_err() {
                                    closer.close(Close::Done);
                                }
                            }),
                        })
                    });
                    let listener = websocket::listen(&listener_config, &self.config.limits, admit)
                        .map_err(failed)?;
                    let bound = listener.local_addr();
                    state.set_local_addr(bound);
                    info!(address = %bound, "websocket link listening");
                    register_cleanup(
                        ctx,
                        stop.clone(),
                        Some(listener),
                        state.clone(),
                        tracker.clone(),
                    )?;
                    spawn_closing_watcher(&tracker, activity.clone(), stop.clone(), state.clone());
                    let driver_ctx = ctx.clone();
                    let driver_tracker = tracker.clone();
                    tracker.spawn(async move {
                        accept_loop(
                            driver_ctx,
                            registry,
                            owner_id,
                            state,
                            activity,
                            accepted,
                            driver_tracker,
                            stop,
                        )
                        .await;
                    });
                }
            }
            Ok(Effect::Done)
        })
    }
}

fn spawn_closing_watcher(
    tracker: &TaskTracker,
    activity: Arc<ProcessActivity>,
    stop: CancellationToken,
    state: Arc<LinkState>,
) {
    tracker.spawn(async move {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {}
            _ = activity.closing() => {
                stop.cancel();
                if let Some((owner_id, registry)) = state.begin_close() {
                    registry.retire_owner(owner_id).await;
                }
            }
        }
    });
}

async fn wait_published(activity: &ProcessActivity, stop: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = stop.cancelled() => false,
        published = activity.activated() => published && !stop.is_cancelled() && is_ready(activity),
    }
}

fn register_cleanup(
    ctx: &Ctx,
    stop: CancellationToken,
    listener: Option<websocket::Listener>,
    state: Arc<LinkState>,
    tracker: TaskTracker,
) -> rutis::Result<()> {
    ctx.effect(move || async move {
        stop.cancel();
        drop(listener);
        if let Some((owner_id, registry)) = state.begin_close() {
            registry.retire_owner(owner_id).await;
        }
        tracker.close();
        tracker.wait().await;
        Ok(())
    })?;
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "accept loop needs the host context, shared registry, owner id, lifecycle gates, and task tracker"
)]
async fn accept_loop(
    ctx: Ctx,
    registry: Arc<LinkRegistry>,
    owner_id: u64,
    state: Arc<LinkState>,
    activity: Arc<ProcessActivity>,
    mut accepted: mpsc::UnboundedReceiver<Channel>,
    tracker: TaskTracker,
    stop: CancellationToken,
) {
    if !wait_published(&activity, &stop).await {
        accepted.close();
        while let Some(channel) = accepted.recv().await {
            channel.closer.close(Close::Done);
        }
        return;
    }
    loop {
        let next = tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            channel = accepted.recv() => channel,
        };
        let Some(channel) = next else {
            break;
        };
        if stop.is_cancelled() || !is_ready(&activity) {
            channel.closer.close(Close::Done);
            break;
        }
        let task_ctx = ctx.clone();
        let task_registry = registry.clone();
        let task_state = state.clone();
        let task_activity = activity.clone();
        let task_stop = stop.clone();
        tracker.spawn(async move {
            let _ = mount_and_watch(
                task_ctx,
                task_registry,
                owner_id,
                task_state,
                task_activity,
                channel,
                None,
                task_stop,
            )
            .await;
        });
    }
    accepted.close();
    while let Some(channel) = accepted.recv().await {
        channel.closer.close(Close::Done);
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "dial loop needs the host context, shared registry, owner id, lifecycle gates, and dial configuration"
)]
async fn dial_loop(
    ctx: Ctx,
    registry: Arc<LinkRegistry>,
    owner_id: u64,
    state: Arc<LinkState>,
    activity: Arc<ProcessActivity>,
    config: DialConfig,
    limits: Limits,
    stop: CancellationToken,
) {
    if !wait_published(&activity, &stop).await {
        return;
    }
    let expected_protocol = protocol();
    let mut delay = config.reconnect.base_delay;
    while !stop.is_cancelled() && is_ready(&activity) {
        let dialed = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            result = websocket::dial(
                &config.address,
                &expected_protocol,
                Some(&config.credential),
                &config.trust,
                &limits,
            ) => result,
        };
        let next_delay = match dialed {
            Ok(channel) => {
                let connected_at = Instant::now();
                info!(address = %config.address, "websocket link connected");
                let established = mount_and_watch(
                    ctx.clone(),
                    registry.clone(),
                    owner_id,
                    state.clone(),
                    activity.clone(),
                    channel,
                    config.expected_peer.as_ref(),
                    stop.clone(),
                )
                .await;
                if stop.is_cancelled() || !is_ready(&activity) {
                    break;
                }
                if established && connected_at.elapsed() >= config.reconnect.base_delay {
                    delay = config.reconnect.base_delay;
                    config.reconnect.base_delay
                } else {
                    let current = delay;
                    delay = delay.saturating_mul(2).min(config.reconnect.max_delay);
                    current
                }
            }
            Err(error) => {
                warn!(address = %config.address, %error, "websocket link dial failed");
                let current = delay;
                delay = delay.saturating_mul(2).min(config.reconnect.max_delay);
                current
            }
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(next_delay) => {}
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "session mounting coordinates handshake, host-wide peer replacement, lifecycle gating, and cleanup"
)]
async fn mount_and_watch(
    ctx: Ctx,
    registry: Arc<LinkRegistry>,
    owner_id: u64,
    state: Arc<LinkState>,
    activity: Arc<ProcessActivity>,
    channel: Channel,
    expected_peer: Option<&PeerId>,
    stop: CancellationToken,
) -> bool {
    let closer = channel.closer.clone();
    if stop.is_cancelled() || state.is_closing() || !is_ready(&activity) {
        closer.close(Close::Done);
        return false;
    }
    let greeted = tokio::select! {
        biased;
        _ = stop.cancelled() => {
            closer.close(Close::Done);
            return false;
        }
        result = Session::handshake(&ctx, channel) => match result {
            Ok(greeted) => greeted,
            Err(error) => {
                warn!(%error, "websocket link handshake failed");
                return false;
            }
        }
    };
    let peer_id = match PeerId::new(greeted.id()) {
        Ok(id) => id,
        Err(error) => {
            warn!(peer = greeted.id(), %error, "websocket link invalid peer id");
            return false;
        }
    };
    if let Some(expected) = expected_peer
        && peer_id != *expected
    {
        warn!(
            expected = expected.as_str(),
            actual = peer_id.as_str(),
            "websocket link peer id mismatch"
        );
        return false;
    }
    let peer_lock = registry.peer_lock(&peer_id);
    let peer_guard = tokio::select! {
        biased;
        _ = stop.cancelled() => return false,
        guard = peer_lock.lock() => guard,
    };
    if stop.is_cancelled() || state.is_closing() || !is_ready(&activity) {
        return false;
    }
    if let Some(previous) = registry.take_active(&peer_id) {
        let _ = previous.session.dispose().await;
    }
    if stop.is_cancelled() || state.is_closing() || !is_ready(&activity) {
        return false;
    }
    let session = ctx.plugin(greeted);
    let started = match wait_session_active(&session, SESSION_START_TIMEOUT, &stop).await {
        Ok(()) => true,
        Err(reason) => {
            if !stop.is_cancelled() {
                warn!(
                    peer = peer_id.as_str(),
                    reason, "websocket link session failed to start"
                );
            }
            false
        }
    };
    if !started || stop.is_cancelled() || state.is_closing() || !is_ready(&activity) {
        let _ = session.dispose().await;
        return false;
    }
    let Some(generation) = registry.record_connected(owner_id, peer_id.clone(), session.clone())
    else {
        let _ = session.dispose().await;
        return false;
    };
    if stop.is_cancelled() || state.is_closing() || !is_ready(&activity) {
        registry.remove_if_current(&peer_id, generation);
        let _ = session.dispose().await;
        return false;
    }
    info!(
        peer = peer_id.as_str(),
        generation, "websocket link session mounted"
    );
    drop(peer_guard);
    wait_session_end(&session, &stop).await;
    registry
        .retire_peer_if_generation(&peer_id, generation)
        .await;
    true
}

async fn wait_session_active(
    session: &FiberView,
    timeout: Duration,
    stop: &CancellationToken,
) -> Result<(), String> {
    let mut states = session.watch();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snapshot = states.borrow_and_update().clone();
        match snapshot.state {
            FiberState::Active => return Ok(()),
            FiberState::Failed => {
                return Err(snapshot
                    .error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "session failed".to_owned()));
            }
            FiberState::Disposed => return Err("session disposed".to_owned()),
            _ => {}
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => return Err("link closing".to_owned()),
            changed = states.changed() => {
                if changed.is_err() {
                    return Err("session watch closed".to_owned());
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err("session start timed out".to_owned());
            }
        }
    }
}

async fn wait_session_end(session: &FiberView, stop: &CancellationToken) {
    let mut states = session.watch();
    loop {
        let state = states.borrow_and_update().state;
        if matches!(state, FiberState::Disposed | FiberState::Failed) {
            return;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            changed = states.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

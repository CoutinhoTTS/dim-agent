use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dim_app_server::link::{
    AdmittedCredential, DialConfig, LinkConfig, LinkConfigError, LinkHandle, LinkPlugin,
    LinkRegistry, LinkRegistryPlugin, ListenConfig, ReconnectPolicy, certificate_sha256_hex,
};
use dim_app_server::{ProcessActivity, ProcessPublication};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use rutis::Ctx;
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, FiberState, InstanceId};
use rutis_bridge::channel::PeerId;
use rutis_bridge::session::{HostDispatch, Reply, Value, call_service, host_key, host_key_in};
use rutis_bridge::websocket::{self, Credential, Limits, ServerTls, Trust};
use rutis_bridge::{LocalId, Session};
use serde_json::json;

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const FAST_RECONNECT: ReconnectPolicy = ReconnectPolicy {
    base_delay: Duration::from_millis(50),
    max_delay: Duration::from_millis(200),
};

struct CounterService {
    next: AtomicU64,
}

impl CounterService {
    fn starting_at(start: u64) -> Self {
        Self {
            next: AtomicU64::new(start),
        }
    }
}

impl HostDispatch for CounterService {
    fn invoke(&self, method: &str, _: Value) -> Reply {
        match method {
            "next" => Ok(json!(self.next.fetch_add(1, Ordering::SeqCst)).into()),
            other => Err(rutis_bridge::session::Error::Remote {
                name: "UnknownMethod".into(),
                message: format!("unknown method {other}"),
                graph: None,
            }),
        }
    }

    fn methods(&self) -> Option<serde_json::Value> {
        Some(json!({ "next": "sync" }))
    }
}

struct CounterPlugin {
    service_name: &'static str,
    start: u64,
}

impl DynPlugin for CounterPlugin {
    fn name(&self) -> &str {
        self.service_name
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        let name = self.service_name;
        let start = self.start;
        Box::pin(async move {
            ctx.provide_at(
                host_key(name),
                Arc::new(CounterService::starting_at(start)) as Arc<dyn HostDispatch>,
            )?;
            Ok(Effect::Done)
        })
    }
}

struct ScopedOnlyPlugin {
    service_name: &'static str,
    instance: InstanceId,
}

impl DynPlugin for ScopedOnlyPlugin {
    fn name(&self) -> &str {
        self.service_name
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        let name = self.service_name;
        let instance = self.instance;
        Box::pin(async move {
            ctx.provide_at(
                host_key_in(name, instance),
                Arc::new(CounterService::starting_at(999)) as Arc<dyn HostDispatch>,
            )?;
            Ok(Effect::Done)
        })
    }
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/websocket_link_tls")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn client_fingerprint(cert_pem: &[u8]) -> String {
    let der = CertificateDer::from_pem_slice(cert_pem).expect("parse client PEM");
    certificate_sha256_hex(der.as_ref())
}

fn server_tls(with_client_ca: bool) -> ServerTls {
    ServerTls {
        certificate_pem: fixture_bytes("server.pem"),
        key_pem: fixture_bytes("server-key.pem"),
        client_ca_pem: with_client_ca.then(|| fixture_bytes("ca.pem")),
    }
}

fn kernel_root(id: &str) -> Ctx {
    let root = Ctx::root().expect("create root");
    root.provide(LocalId(PeerId::new(id).expect("valid peer id")))
        .expect("provide LocalId");
    root.provide_as::<ProcessActivity>(Arc::new(ProcessActivity::default()))
        .expect("provide ProcessActivity");
    root.provide_as::<LinkRegistry>(Arc::new(LinkRegistry::new()))
        .expect("provide LinkRegistry");
    root
}

async fn wait_fiber_active(
    fiber: &rutis::host::FiberView,
    timeout: Duration,
) -> Result<(), String> {
    let mut states = fiber.watch();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let snapshot = states.borrow_and_update().clone();
        match snapshot.state {
            FiberState::Active => return Ok(()),
            FiberState::Failed => {
                return Err(snapshot
                    .error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "fiber failed".to_owned()));
            }
            FiberState::Disposed => return Err("fiber disposed".to_owned()),
            _ => {}
        }
        tokio::select! {
            changed = states.changed() => {
                if changed.is_err() {
                    return Err("fiber watch closed".to_owned());
                }
            }
            _ = tokio::time::sleep_until(deadline) => return Err("fiber timed out".to_owned()),
        }
    }
}

async fn wait_until<F>(description: &str, mut predicate: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
    loop {
        if predicate() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn start_listener(
    root: &Ctx,
    config: ListenConfig,
) -> (rutis::host::FiberView, LinkHandle, SocketAddr) {
    let plugin = LinkPlugin::new(LinkConfig::listen(config).expect("valid listen config"));
    let handle = plugin.handle();
    let fiber = root.plugin(plugin);
    wait_fiber_active(&fiber, WAIT_TIMEOUT)
        .await
        .expect("listener running");
    let addr = handle.local_addr().expect("listener bound address");
    (fiber, handle, addr)
}

async fn start_dialer(root: &Ctx, config: DialConfig) -> (rutis::host::FiberView, LinkHandle) {
    let plugin = LinkPlugin::new(LinkConfig::dial(config).expect("valid dial config"));
    let handle = plugin.handle();
    let fiber = root.plugin(plugin);
    wait_fiber_active(&fiber, WAIT_TIMEOUT)
        .await
        .expect("dialer running");
    (fiber, handle)
}

#[tokio::test(flavor = "multi_thread")]
async fn ws_loopback_shares_process_services_both_ways_and_keeps_instance_services_local() {
    let listener_root = kernel_root("listener");
    let listener_instance = listener_root.instance();
    wait_fiber_active(
        &listener_root.plugin(CounterPlugin {
            service_name: "listenerClock",
            start: 10,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    wait_fiber_active(
        &listener_root.plugin(ScopedOnlyPlugin {
            service_name: "branchLocal",
            instance: listener_instance,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();

    let (listener_link, listener_handle, addr) = start_listener(
        &listener_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("loopback-token".into())],
        },
    )
    .await;

    let dialer_root = kernel_root("dialer");
    let dialer_instance = dialer_root.instance();
    wait_fiber_active(
        &dialer_root.plugin(CounterPlugin {
            service_name: "dialerCounter",
            start: 50,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    wait_fiber_active(
        &dialer_root.plugin(ScopedOnlyPlugin {
            service_name: "sessionLocal",
            instance: dialer_instance,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();

    let (dialer_link, dialer_handle) = start_dialer(
        &dialer_root,
        DialConfig {
            address: format!("ws://{addr}/rutis"),
            credential: Credential::Bearer("loopback-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("listener").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;

    wait_until("dialer sees listenerClock", || {
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key("listenerClock"))
            .is_some()
    })
    .await;
    wait_until("listener sees dialerCounter", || {
        listener_root
            .get_at::<dyn HostDispatch>(&host_key("dialerCounter"))
            .is_some()
    })
    .await;

    let from_listener: u64 = call_service(&dialer_root, "listenerClock", "next", ())
        .await
        .expect("call listenerClock from dialer");
    assert_eq!(from_listener, 10);

    let from_dialer: u64 = call_service(&listener_root, "dialerCounter", "next", ())
        .await
        .expect("call dialerCounter from listener");
    assert_eq!(from_dialer, 50);

    assert!(
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key("branchLocal"))
            .is_none(),
        "instance-scoped service must not cross as root service"
    );
    assert!(
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key_in("branchLocal", listener_instance))
            .is_none(),
        "instance-scoped service must not cross with its instance key"
    );
    assert!(
        listener_root
            .get_at::<dyn HostDispatch>(&host_key("sessionLocal"))
            .is_none(),
        "dialer instance-scoped service must stay local"
    );
    assert_eq!(
        listener_handle.generation(&PeerId::new("dialer").unwrap()),
        Some(1)
    );
    assert_eq!(
        dialer_handle.generation(&PeerId::new("listener").unwrap()),
        Some(1)
    );

    dialer_link.dispose().await.expect("dispose dialer link");

    wait_until("listenerClock withdrawn on dialer", || {
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key("listenerClock"))
            .is_none()
    })
    .await;
    wait_until("dialerCounter withdrawn on listener", || {
        listener_root
            .get_at::<dyn HostDispatch>(&host_key("dialerCounter"))
            .is_none()
    })
    .await;
    wait_until("listener clears disconnected peer", || {
        listener_handle.connected_peers().is_empty()
    })
    .await;
    assert!(dialer_handle.connected_peers().is_empty());

    listener_link
        .dispose()
        .await
        .expect("dispose listener link");
    assert!(listener_handle.local_addr().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn wss_bearer_and_mtls_enforce_credentials() {
    let ca_pem = fixture_bytes("ca.pem");
    let client_pem = fixture_bytes("client.pem");
    let client_key = fixture_bytes("client-key.pem");
    let other_client_pem = fixture_bytes("other-client.pem");
    let other_client_key = fixture_bytes("other-client-key.pem");
    let admitted_fp = format!("sha256:{}", client_fingerprint(&client_pem));

    let listener_root = kernel_root("tls-listener");
    wait_fiber_active(
        &listener_root.plugin(CounterPlugin {
            service_name: "secureClock",
            start: 1,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();

    let (listener_link, listener_handle, addr) = start_listener(
        &listener_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: Some(server_tls(true)),
            credentials: vec![
                AdmittedCredential::Bearer("wss-valid-token".into()),
                AdmittedCredential::CertificateFingerprint(admitted_fp),
            ],
        },
    )
    .await;

    let protocol = format!("rutis.{}", rutis_bridge::session::ENDPOINT_PROTOCOL);
    let wrong_bearer = websocket::dial(
        &format!("wss://localhost:{}/rutis", addr.port()),
        &protocol,
        Some(&Credential::Bearer("wrong-token".into())),
        &Trust::only(ca_pem.clone()),
        &Limits::default(),
    )
    .await;
    assert!(
        matches!(
            wrong_bearer,
            Err(rutis_bridge::channel::ConnectError::AuthRejected { .. })
        ),
        "wrong bearer must be rejected"
    );

    let wrong_cert = websocket::dial(
        &format!("wss://127.0.0.1:{}/rutis", addr.port()),
        &protocol,
        Some(&Credential::ClientCertificate {
            chain_pem: other_client_pem,
            key_pem: other_client_key,
        }),
        &Trust::only(ca_pem.clone()),
        &Limits::default(),
    )
    .await;
    assert!(
        matches!(
            wrong_cert,
            Err(rutis_bridge::channel::ConnectError::AuthRejected { .. })
        ),
        "unpinned client certificate must be rejected"
    );

    let bearer_root = kernel_root("bearer-peer");
    let (bearer_link, _) = start_dialer(
        &bearer_root,
        DialConfig {
            address: format!("wss://localhost:{}/rutis", addr.port()),
            credential: Credential::Bearer("wss-valid-token".into()),
            trust: Trust::only(ca_pem.clone()),
            expected_peer: Some(PeerId::new("tls-listener").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;
    wait_until("bearer peer sees secureClock", || {
        bearer_root
            .get_at::<dyn HostDispatch>(&host_key("secureClock"))
            .is_some()
    })
    .await;
    let first: u64 = call_service(&bearer_root, "secureClock", "next", ())
        .await
        .expect("call secureClock over wss bearer");
    assert_eq!(first, 1);

    let mtls_root = kernel_root("mtls-peer");
    let (mtls_link, _) = start_dialer(
        &mtls_root,
        DialConfig {
            address: format!("wss://127.0.0.1:{}/rutis", addr.port()),
            credential: Credential::ClientCertificate {
                chain_pem: client_pem,
                key_pem: client_key,
            },
            trust: Trust::only(ca_pem),
            expected_peer: Some(PeerId::new("tls-listener").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;
    wait_until("mtls peer sees secureClock", || {
        mtls_root
            .get_at::<dyn HostDispatch>(&host_key("secureClock"))
            .is_some()
    })
    .await;
    let second: u64 = call_service(&mtls_root, "secureClock", "next", ())
        .await
        .expect("call secureClock over mTLS");
    assert_eq!(second, 2);

    assert_eq!(listener_handle.connected_peers().len(), 2);

    bearer_link.dispose().await.unwrap();
    mtls_link.dispose().await.unwrap();
    listener_link.dispose().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn dialer_reconnects_with_backoff_after_failure_and_session_drop() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let dialer_root = kernel_root("reconnecting-dialer");
    let (dialer_link, dialer_handle) = start_dialer(
        &dialer_root,
        DialConfig {
            address: format!("ws://{addr}/rutis"),
            credential: Credential::Bearer("retry-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("restartable-server").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(dialer_handle.connected_peers().is_empty());

    let server_one = kernel_root("restartable-server");
    wait_fiber_active(
        &server_one.plugin(CounterPlugin {
            service_name: "serverPulse",
            start: 100,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (listener_one, _, _) = start_listener(
        &server_one,
        ListenConfig {
            bind: addr,
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("retry-token".into())],
        },
    )
    .await;

    wait_until("dialer connects on generation 1", || {
        dialer_handle.generation(&PeerId::new("restartable-server").unwrap()) == Some(1)
            && dialer_root
                .get_at::<dyn HostDispatch>(&host_key("serverPulse"))
                .is_some()
    })
    .await;
    let v1: u64 = call_service(&dialer_root, "serverPulse", "next", ())
        .await
        .unwrap();
    assert_eq!(v1, 100);

    listener_one.dispose().await.unwrap();
    wait_until("dialer withdraws serverPulse after drop", || {
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key("serverPulse"))
            .is_none()
            && dialer_handle.connected_peers().is_empty()
    })
    .await;

    let server_two = kernel_root("restartable-server");
    wait_fiber_active(
        &server_two.plugin(CounterPlugin {
            service_name: "serverPulse",
            start: 200,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (listener_two, _, _) = start_listener(
        &server_two,
        ListenConfig {
            bind: addr,
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("retry-token".into())],
        },
    )
    .await;

    wait_until("dialer reconnects on generation 2", || {
        dialer_handle.generation(&PeerId::new("restartable-server").unwrap()) == Some(2)
            && dialer_root
                .get_at::<dyn HostDispatch>(&host_key("serverPulse"))
                .is_some()
    })
    .await;
    let v2: u64 = call_service(&dialer_root, "serverPulse", "next", ())
        .await
        .unwrap();
    assert_eq!(v2, 200);

    dialer_link.dispose().await.unwrap();
    listener_two.dispose().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn same_peer_reconnect_disposes_previous_session_before_mounting_replacement() {
    let listener_root = kernel_root("main-kernel");
    let (listener_link, listener_handle, addr) = start_listener(
        &listener_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("replace-token".into())],
        },
    )
    .await;

    let peer_b = kernel_root("peer-b");
    wait_fiber_active(
        &peer_b.plugin(CounterPlugin {
            service_name: "peerBCounter",
            start: 500,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (peer_b_link, _) = start_dialer(
        &peer_b,
        DialConfig {
            address: format!("ws://{addr}/rutis"),
            credential: Credential::Bearer("replace-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("main-kernel").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;
    wait_until("listener mounts peer-b", || {
        listener_handle.generation(&PeerId::new("peer-b").unwrap()) == Some(1)
            && listener_root
                .get_at::<dyn HostDispatch>(&host_key("peerBCounter"))
                .is_some()
    })
    .await;

    let protocol = format!("rutis.{}", rutis_bridge::session::ENDPOINT_PROTOCOL);
    let peer_one = kernel_root("peer-a");
    wait_fiber_active(
        &peer_one.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 1,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let channel_one = websocket::dial(
        &format!("ws://{addr}/rutis"),
        &protocol,
        Some(&Credential::Bearer("replace-token".into())),
        &Trust::default(),
        &Limits::default(),
    )
    .await
    .expect("first peer-a dial");
    let session_one = peer_one.plugin(Session::new(channel_one));

    wait_until("listener mounts peer-a generation 1", || {
        listener_handle.generation(&PeerId::new("peer-a").unwrap()) == Some(2)
            && listener_root
                .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                .is_some()
    })
    .await;
    let from_gen1: u64 = call_service(&listener_root, "peerCounter", "next", ())
        .await
        .unwrap();
    assert_eq!(from_gen1, 1);

    let peer_two = kernel_root("peer-a");
    wait_fiber_active(
        &peer_two.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 100,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let channel_two = websocket::dial(
        &format!("ws://{addr}/rutis"),
        &protocol,
        Some(&Credential::Bearer("replace-token".into())),
        &Trust::default(),
        &Limits::default(),
    )
    .await
    .expect("second peer-a dial");
    let session_two = peer_two.plugin(Session::new(channel_two));

    wait_until("listener replaces peer-a with generation 3", || {
        listener_handle.generation(&PeerId::new("peer-a").unwrap()) == Some(3)
            && listener_root
                .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                .is_some()
    })
    .await;
    wait_until("superseded session ends on peer_one", || {
        matches!(
            session_one.watch().borrow().state,
            FiberState::Disposed | FiberState::Failed
        )
    })
    .await;

    let from_gen2: u64 = call_service(&listener_root, "peerCounter", "next", ())
        .await
        .expect("call peerCounter from generation 2 without ServiceExists collision");
    assert_eq!(from_gen2, 100);

    assert_eq!(
        listener_handle.generation(&PeerId::new("peer-b").unwrap()),
        Some(1),
        "replacing peer-a must not disturb peer-b"
    );
    let from_peer_b: u64 = call_service(&listener_root, "peerBCounter", "next", ())
        .await
        .expect("peer-b remains callable after peer-a replacement");
    assert_eq!(from_peer_b, 500);

    peer_b_link.dispose().await.unwrap();
    session_two.dispose().await.unwrap();
    session_one.dispose().await.unwrap();
    listener_link.dispose().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn expected_peer_mismatch_refuses_session() {
    let listener_root = kernel_root("actual-server");
    wait_fiber_active(
        &listener_root.plugin(CounterPlugin {
            service_name: "hiddenService",
            start: 1,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (listener_link, _, addr) = start_listener(
        &listener_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("peer-check-token".into())],
        },
    )
    .await;

    let dialer_root = kernel_root("strict-dialer");
    let (dialer_link, dialer_handle) = start_dialer(
        &dialer_root,
        DialConfig {
            address: format!("ws://{addr}/rutis"),
            credential: Credential::Bearer("peer-check-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("different-server").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(dialer_handle.connected_peers().is_empty());
    assert!(
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key("hiddenService"))
            .is_none()
    );

    dialer_link.dispose().await.unwrap();
    listener_link.dispose().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn config_and_preflight_reject_invalid_inputs() {
    assert!(matches!(
        LinkConfig::dial(DialConfig {
            address: "ws://example.com:9443/rutis".into(),
            credential: Credential::Bearer("token".into()),
            trust: Trust::default(),
            expected_peer: None,
            reconnect: ReconnectPolicy::default(),
        }),
        Err(LinkConfigError::TlsRequired { .. })
    ));

    assert!(matches!(
        LinkConfig::dial(DialConfig {
            address: "ws://127.0.0.1:9443/rutis".into(),
            credential: Credential::Bearer(String::new()),
            trust: Trust::default(),
            expected_peer: None,
            reconnect: ReconnectPolicy::default(),
        }),
        Err(LinkConfigError::EmptyBearerToken)
    ));

    assert!(matches!(
        LinkConfig::dial(DialConfig {
            address: "ws://127.0.0.1:9443/rutis".into(),
            credential: Credential::Bearer("token".into()),
            trust: Trust::default(),
            expected_peer: None,
            reconnect: ReconnectPolicy {
                base_delay: Duration::from_secs(5),
                max_delay: Duration::from_secs(1),
            },
        }),
        Err(LinkConfigError::InvalidReconnectPolicy)
    ));

    assert!(matches!(
        LinkConfig::listen(ListenConfig {
            bind: "0.0.0.0:9443".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("token".into())],
        }),
        Err(LinkConfigError::TlsRequired { .. })
    ));

    assert!(matches!(
        LinkConfig::listen(ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("token".into())],
        }),
        Err(LinkConfigError::InvalidPath { .. })
    ));

    assert!(matches!(
        LinkConfig::listen(ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![],
        }),
        Err(LinkConfigError::MissingCredentials)
    ));

    assert!(matches!(
        LinkConfig::listen(ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: Some(server_tls(false)),
            credentials: vec![AdmittedCredential::CertificateFingerprint("a".repeat(64))],
        }),
        Err(LinkConfigError::MissingClientCa)
    ));

    assert!(matches!(
        LinkConfig::listen(ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: Some(server_tls(true)),
            credentials: vec![AdmittedCredential::CertificateFingerprint("not-hex".into())],
        }),
        Err(LinkConfigError::InvalidFingerprint { .. })
    ));

    assert!(matches!(
        LinkConfig::dial(DialConfig {
            address: "ws://127.0.0.1:9443/rutis".into(),
            credential: Credential::ClientCertificate {
                chain_pem: b"cert".to_vec(),
                key_pem: b"key".to_vec(),
            },
            trust: Trust::default(),
            expected_peer: None,
            reconnect: ReconnectPolicy::default(),
        }),
        Err(LinkConfigError::TlsRequired { .. })
    ));

    let zero_ping = Limits {
        ping: Duration::ZERO,
        ..Limits::default()
    };
    assert!(matches!(
        LinkConfig::dial(DialConfig {
            address: "ws://127.0.0.1:9443/rutis".into(),
            credential: Credential::Bearer("token".into()),
            trust: Trust::default(),
            expected_peer: None,
            reconnect: ReconnectPolicy::default(),
        })
        .unwrap()
        .with_limits(zero_ping.clone()),
        Err(LinkConfigError::InvalidLimits { .. })
    ));
    assert!(matches!(
        LinkConfig::listen(ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("token".into())],
        })
        .unwrap()
        .with_limits(zero_ping),
        Err(LinkConfigError::InvalidLimits { .. })
    ));

    let custom_limits = Limits {
        ping: Duration::from_secs(1),
        timeout: Duration::from_secs(5),
        ..Limits::default()
    };
    let listener_root = kernel_root("limits-listener");
    wait_fiber_active(
        &listener_root.plugin(CounterPlugin {
            service_name: "limitsClock",
            start: 42,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let listener_cfg = LinkConfig::listen(ListenConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        path: "/rutis".into(),
        tls: None,
        credentials: vec![AdmittedCredential::Bearer("limits-token".into())],
    })
    .unwrap()
    .with_limits(custom_limits.clone())
    .unwrap();
    let listener_plugin = LinkPlugin::new(listener_cfg);
    let listener_handle = listener_plugin.handle();
    let listener_fiber = listener_root.plugin(listener_plugin);
    wait_fiber_active(&listener_fiber, WAIT_TIMEOUT)
        .await
        .unwrap();
    let addr = listener_handle.local_addr().expect("listener bound");

    let dialer_root = kernel_root("limits-dialer");
    let dialer_cfg = LinkConfig::dial(DialConfig {
        address: format!("ws://{addr}/rutis"),
        credential: Credential::Bearer("limits-token".into()),
        trust: Trust::default(),
        expected_peer: Some(PeerId::new("limits-listener").unwrap()),
        reconnect: FAST_RECONNECT,
    })
    .unwrap()
    .with_limits(custom_limits)
    .unwrap();
    let dialer_plugin = LinkPlugin::new(dialer_cfg);
    let dialer_fiber = dialer_root.plugin(dialer_plugin);
    wait_fiber_active(&dialer_fiber, WAIT_TIMEOUT)
        .await
        .unwrap();

    wait_until("dialer mounts limitsClock with custom limits", || {
        dialer_root
            .get_at::<dyn HostDispatch>(&host_key("limitsClock"))
            .is_some()
    })
    .await;
    let value: u64 = call_service(&dialer_root, "limitsClock", "next", ())
        .await
        .expect("custom positive ping limits must establish a working session");
    assert_eq!(value, 42);
    dialer_fiber.dispose().await.unwrap();
    listener_fiber.dispose().await.unwrap();

    assert!(matches!(
        LinkConfig::dial(DialConfig {
            address: "ws://127.0.0.1:9443/rutis".into(),
            credential: Credential::Bearer("token".into()),
            trust: Trust::default(),
            expected_peer: None,
            reconnect: ReconnectPolicy {
                base_delay: Duration::MAX,
                max_delay: Duration::MAX,
            },
        }),
        Err(LinkConfigError::InvalidReconnectPolicy)
    ));

    let root_without_id = Ctx::root().unwrap();
    root_without_id
        .provide_as::<ProcessActivity>(Arc::new(ProcessActivity::default()))
        .unwrap();
    root_without_id
        .provide_as::<LinkRegistry>(Arc::new(LinkRegistry::new()))
        .unwrap();
    let config = LinkConfig::listen(ListenConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        path: "/rutis".into(),
        tls: None,
        credentials: vec![AdmittedCredential::Bearer("token".into())],
    })
    .unwrap();
    let fiber = root_without_id.plugin(LinkPlugin::new(config));
    assert!(
        wait_fiber_active(&fiber, Duration::from_secs(2))
            .await
            .is_err(),
        "missing LocalId must fail apply"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_direction_same_peer_replacement_uses_shared_host_registry_and_keeps_other_peers() {
    let main_root = Ctx::root().expect("create main root");
    main_root
        .provide(LocalId(PeerId::new("main-kernel").unwrap()))
        .unwrap();
    main_root
        .provide_as::<ProcessActivity>(Arc::new(ProcessActivity::default()))
        .unwrap();
    let registry_fiber = main_root.plugin(LinkRegistryPlugin);
    wait_fiber_active(&registry_fiber, WAIT_TIMEOUT)
        .await
        .unwrap();
    let registry = main_root
        .get::<LinkRegistry>()
        .expect("LinkRegistry provided on main root");

    let (main_listen_fiber, main_listen_handle, main_addr) = start_listener(
        &main_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("cross-token".into())],
        },
    )
    .await;

    let peer_a_gen1_root = kernel_root("peer-a");
    wait_fiber_active(
        &peer_a_gen1_root.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 1,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (peer_a_gen1_listen, peer_a_gen1_handle, peer_a_addr) = start_listener(
        &peer_a_gen1_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("cross-token".into())],
        },
    )
    .await;

    let (main_dial_fiber, main_dial_handle) = start_dialer(
        &main_root,
        DialConfig {
            address: format!("ws://{peer_a_addr}/rutis"),
            credential: Credential::Bearer("cross-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("peer-a").unwrap()),
            reconnect: ReconnectPolicy {
                base_delay: Duration::from_secs(30),
                max_delay: Duration::from_secs(30),
            },
        },
    )
    .await;

    let peer_a = PeerId::new("peer-a").unwrap();
    let peer_b = PeerId::new("peer-b").unwrap();
    wait_until("main dials peer-a generation 1", || {
        registry.generation(&peer_a) == Some(1)
            && main_dial_handle.generation(&peer_a) == Some(1)
            && main_listen_handle.generation(&peer_a).is_none()
            && main_root
                .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                .is_some()
    })
    .await;
    let first: u64 = call_service(&main_root, "peerCounter", "next", ())
        .await
        .unwrap();
    assert_eq!(first, 1);

    let peer_b_root = kernel_root("peer-b");
    wait_fiber_active(
        &peer_b_root.plugin(CounterPlugin {
            service_name: "peerBCounter",
            start: 500,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (peer_b_dial, _) = start_dialer(
        &peer_b_root,
        DialConfig {
            address: format!("ws://{main_addr}/rutis"),
            credential: Credential::Bearer("cross-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("main-kernel").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;
    wait_until("main listener mounts peer-b", || {
        registry.generation(&peer_b) == Some(2)
            && main_listen_handle.generation(&peer_b) == Some(2)
            && main_root
                .get_at::<dyn HostDispatch>(&host_key("peerBCounter"))
                .is_some()
    })
    .await;

    let peer_a_gen2_root = kernel_root("peer-a");
    wait_fiber_active(
        &peer_a_gen2_root.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 100,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (peer_a_gen2_dial, _) = start_dialer(
        &peer_a_gen2_root,
        DialConfig {
            address: format!("ws://{main_addr}/rutis"),
            credential: Credential::Bearer("cross-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("main-kernel").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;

    wait_until("listener replaces dialed peer-a with generation 3", || {
        registry.generation(&peer_a) == Some(3)
            && main_listen_handle.generation(&peer_a) == Some(3)
            && main_dial_handle.generation(&peer_a).is_none()
            && peer_a_gen1_handle
                .generation(&PeerId::new("main-kernel").unwrap())
                .is_none()
            && main_root
                .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                .is_some()
    })
    .await;

    let second: u64 = call_service(&main_root, "peerCounter", "next", ())
        .await
        .expect("call peerCounter from gen-2 listener mount");
    assert_eq!(second, 100);

    assert_eq!(registry.generation(&peer_b), Some(2));
    assert_eq!(main_listen_handle.generation(&peer_b), Some(2));
    let peer_b_val: u64 = call_service(&main_root, "peerBCounter", "next", ())
        .await
        .expect("peer-b stays callable during cross-direction peer-a replacement");
    assert_eq!(peer_b_val, 500);

    peer_a_gen2_dial.dispose().await.unwrap();
    peer_b_dial.dispose().await.unwrap();
    main_dial_fiber.dispose().await.unwrap();
    peer_a_gen1_listen.dispose().await.unwrap();
    main_listen_fiber.dispose().await.unwrap();
    registry_fiber.dispose().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn dial_and_listen_respect_host_publication_rollback_and_closing() {
    let remote_root = kernel_root("remote-hub");
    wait_fiber_active(
        &remote_root.plugin(CounterPlugin {
            service_name: "remoteHubClock",
            start: 700,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (remote_listen, remote_handle, remote_addr) = start_listener(
        &remote_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("pub-token".into())],
        },
    )
    .await;

    let protocol = format!("rutis.{}", rutis_bridge::session::ENDPOINT_PROTOCOL);

    let rollback_root = Ctx::root().unwrap();
    rollback_root
        .provide(LocalId(PeerId::new("rollback-host").unwrap()))
        .unwrap();
    let (rollback_activity, rollback_pub) = ProcessPublication::pending();
    rollback_root
        .provide_as::<ProcessActivity>(rollback_activity)
        .unwrap();
    let rollback_reg = rollback_root.plugin(LinkRegistryPlugin);
    wait_fiber_active(&rollback_reg, WAIT_TIMEOUT)
        .await
        .unwrap();
    wait_fiber_active(
        &rollback_root.plugin(CounterPlugin {
            service_name: "earlyService",
            start: 1,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (rb_listen, _, rb_addr) = start_listener(
        &rollback_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("pub-token".into())],
        },
    )
    .await;
    let (rb_dial, _) = start_dialer(
        &rollback_root,
        DialConfig {
            address: format!("ws://{remote_addr}/rutis"),
            credential: Credential::Bearer("pub-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("remote-hub").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;

    assert!(
        websocket::dial(
            &format!("ws://{rb_addr}/rutis"),
            &protocol,
            Some(&Credential::Bearer("pub-token".into())),
            &Trust::default(),
            &Limits::default(),
        )
        .await
        .is_err(),
        "listener must refuse inbound upgrades before host publication"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        remote_handle.connected_peers().is_empty(),
        "dialer must not connect before host publication"
    );

    rollback_pub.close();
    rb_dial.dispose().await.unwrap();
    rb_listen.dispose().await.unwrap();
    rollback_reg.dispose().await.unwrap();
    assert!(remote_handle.connected_peers().is_empty());

    let host_root = Ctx::root().unwrap();
    host_root
        .provide(LocalId(PeerId::new("delayed-host").unwrap()))
        .unwrap();
    let (host_activity, host_pub) = ProcessPublication::pending();
    host_root
        .provide_as::<ProcessActivity>(host_activity)
        .unwrap();
    let host_reg_fiber = host_root.plugin(LinkRegistryPlugin);
    wait_fiber_active(&host_reg_fiber, WAIT_TIMEOUT)
        .await
        .unwrap();
    let host_registry = host_root.get::<LinkRegistry>().unwrap();
    wait_fiber_active(
        &host_root.plugin(CounterPlugin {
            service_name: "publishedService",
            start: 77,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();

    let (host_listen, _, host_addr) = start_listener(
        &host_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("pub-token".into())],
        },
    )
    .await;
    let (host_dial, _) = start_dialer(
        &host_root,
        DialConfig {
            address: format!("ws://{remote_addr}/rutis"),
            credential: Credential::Bearer("pub-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("remote-hub").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;

    assert!(
        websocket::dial(
            &format!("ws://{host_addr}/rutis"),
            &protocol,
            Some(&Credential::Bearer("pub-token".into())),
            &Trust::default(),
            &Limits::default(),
        )
        .await
        .is_err(),
        "unpublished listener must reject inbound upgrades"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        remote_handle.connected_peers().is_empty(),
        "unpublished dialer must stay idle"
    );

    host_pub.publish();

    wait_until("published dialer connects to remote-hub", || {
        host_registry.generation(&PeerId::new("remote-hub").unwrap()) == Some(1)
            && host_root
                .get_at::<dyn HostDispatch>(&host_key("remoteHubClock"))
                .is_some()
            && remote_root
                .get_at::<dyn HostDispatch>(&host_key("publishedService"))
                .is_some()
    })
    .await;
    let from_remote: u64 = call_service(&host_root, "remoteHubClock", "next", ())
        .await
        .unwrap();
    assert_eq!(from_remote, 700);
    let from_host: u64 = call_service(&remote_root, "publishedService", "next", ())
        .await
        .unwrap();
    assert_eq!(from_host, 77);

    let inbound_root = kernel_root("inbound-peer");
    wait_fiber_active(
        &inbound_root.plugin(CounterPlugin {
            service_name: "inboundClock",
            start: 88,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (inbound_dial, _) = start_dialer(
        &inbound_root,
        DialConfig {
            address: format!("ws://{host_addr}/rutis"),
            credential: Credential::Bearer("pub-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("delayed-host").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;
    wait_until("published listener admits inbound-peer", || {
        host_registry.generation(&PeerId::new("inbound-peer").unwrap()) == Some(2)
            && host_root
                .get_at::<dyn HostDispatch>(&host_key("inboundClock"))
                .is_some()
    })
    .await;
    let from_inbound: u64 = call_service(&host_root, "inboundClock", "next", ())
        .await
        .unwrap();
    assert_eq!(from_inbound, 88);

    host_pub.close();
    wait_until("closing tears down active sessions before unload", || {
        host_registry.connected_peers().is_empty()
            && remote_handle.connected_peers().is_empty()
            && remote_root
                .get_at::<dyn HostDispatch>(&host_key("publishedService"))
                .is_none()
    })
    .await;
    assert!(
        websocket::dial(
            &format!("ws://{host_addr}/rutis"),
            &protocol,
            Some(&Credential::Bearer("pub-token".into())),
            &Trust::default(),
            &Limits::default(),
        )
        .await
        .is_err(),
        "closing listener must reject new upgrades"
    );

    inbound_dial.dispose().await.unwrap();
    host_dial.dispose().await.unwrap();
    host_listen.dispose().await.unwrap();
    host_reg_fiber.dispose().await.unwrap();
    remote_listen.dispose().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_direction_concurrent_retirement_serializes_disposal_before_replacement() {
    let main_root = Ctx::root().expect("create main root");
    main_root
        .provide(LocalId(PeerId::new("main-kernel").unwrap()))
        .unwrap();
    main_root
        .provide_as::<ProcessActivity>(Arc::new(ProcessActivity::default()))
        .unwrap();
    let registry_fiber = main_root.plugin(LinkRegistryPlugin);
    wait_fiber_active(&registry_fiber, WAIT_TIMEOUT)
        .await
        .unwrap();
    let registry = main_root
        .get::<LinkRegistry>()
        .expect("LinkRegistry provided on main root");

    let (main_listen_fiber, main_listen_handle, main_addr) = start_listener(
        &main_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("retire-token".into())],
        },
    )
    .await;

    let peer_b_root = kernel_root("peer-b");
    wait_fiber_active(
        &peer_b_root.plugin(CounterPlugin {
            service_name: "peerBCounter",
            start: 500,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (peer_b_dial, _) = start_dialer(
        &peer_b_root,
        DialConfig {
            address: format!("ws://{main_addr}/rutis"),
            credential: Credential::Bearer("retire-token".into()),
            trust: Trust::default(),
            expected_peer: Some(PeerId::new("main-kernel").unwrap()),
            reconnect: FAST_RECONNECT,
        },
    )
    .await;
    let peer_a = PeerId::new("peer-a").unwrap();
    let peer_b = PeerId::new("peer-b").unwrap();
    wait_until("main listener mounts peer-b", || {
        registry.generation(&peer_b) == Some(1)
            && main_root
                .get_at::<dyn HostDispatch>(&host_key("peerBCounter"))
                .is_some()
    })
    .await;

    let peer_a_gen1_root = kernel_root("peer-a");
    wait_fiber_active(
        &peer_a_gen1_root.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 1,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();
    let (peer_a_gen1_listen, _, peer_a_addr) = start_listener(
        &peer_a_gen1_root,
        ListenConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            path: "/rutis".into(),
            tls: None,
            credentials: vec![AdmittedCredential::Bearer("retire-token".into())],
        },
    )
    .await;
    let (main_dial_fiber, main_dial_handle) = start_dialer(
        &main_root,
        DialConfig {
            address: format!("ws://{peer_a_addr}/rutis"),
            credential: Credential::Bearer("retire-token".into()),
            trust: Trust::default(),
            expected_peer: Some(peer_a.clone()),
            reconnect: ReconnectPolicy {
                base_delay: Duration::from_secs(30),
                max_delay: Duration::from_secs(30),
            },
        },
    )
    .await;
    wait_until("main dials peer-a generation 2", || {
        registry.generation(&peer_a) == Some(2)
            && main_dial_handle.generation(&peer_a) == Some(2)
            && main_root
                .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                .is_some()
    })
    .await;
    let first: u64 = call_service(&main_root, "peerCounter", "next", ())
        .await
        .unwrap();
    assert_eq!(first, 1);

    let protocol = format!("rutis.{}", rutis_bridge::session::ENDPOINT_PROTOCOL);
    let peer_a_gen2_root = kernel_root("peer-a");
    wait_fiber_active(
        &peer_a_gen2_root.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 100,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();

    let (dispose_result, dial_two_result) = tokio::join!(main_dial_fiber.dispose(), async {
        let channel = websocket::dial(
            &format!("ws://{main_addr}/rutis"),
            &protocol,
            Some(&Credential::Bearer("retire-token".into())),
            &Trust::default(),
            &Limits::default(),
        )
        .await
        .expect("single-shot peer-a gen2 dial");
        peer_a_gen2_root.plugin(Session::new(channel))
    });
    dispose_result.expect("dispose main dial link");
    let session_two = dial_two_result;

    wait_until("listener mounts peer-a gen2 without collision", || {
        registry.generation(&peer_a) == Some(3)
            && main_listen_handle.generation(&peer_a) == Some(3)
            && main_dial_handle.generation(&peer_a).is_none()
            && main_root
                .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                .is_some()
    })
    .await;
    let second: u64 = call_service(&main_root, "peerCounter", "next", ())
        .await
        .expect("call peerCounter from gen2 after concurrent owner retirement");
    assert_eq!(second, 100);

    let peer_a_gen3_root = kernel_root("peer-a");
    wait_fiber_active(
        &peer_a_gen3_root.plugin(CounterPlugin {
            service_name: "peerCounter",
            start: 200,
        }),
        WAIT_TIMEOUT,
    )
    .await
    .unwrap();

    let (session_two_dispose, dial_three_result) = tokio::join!(session_two.dispose(), async {
        let channel = websocket::dial(
            &format!("ws://{main_addr}/rutis"),
            &protocol,
            Some(&Credential::Bearer("retire-token".into())),
            &Trust::default(),
            &Limits::default(),
        )
        .await
        .expect("single-shot peer-a gen3 dial");
        peer_a_gen3_root.plugin(Session::new(channel))
    });
    session_two_dispose.expect("dispose peer-a gen2 session");
    let session_three = dial_three_result;

    wait_until(
        "listener mounts peer-a gen3 after watcher retirement",
        || {
            registry.generation(&peer_a) == Some(4)
                && main_listen_handle.generation(&peer_a) == Some(4)
                && main_root
                    .get_at::<dyn HostDispatch>(&host_key("peerCounter"))
                    .is_some()
        },
    )
    .await;
    let third: u64 = call_service(&main_root, "peerCounter", "next", ())
        .await
        .expect("call peerCounter from gen3 after concurrent watcher retirement");
    assert_eq!(third, 200);

    assert_eq!(registry.generation(&peer_b), Some(1));
    let peer_b_val: u64 = call_service(&main_root, "peerBCounter", "next", ())
        .await
        .expect("peer-b stays callable across concurrent retirements");
    assert_eq!(peer_b_val, 500);

    session_three.dispose().await.unwrap();
    peer_b_dial.dispose().await.unwrap();
    peer_a_gen1_listen.dispose().await.unwrap();
    main_listen_fiber.dispose().await.unwrap();
    registry_fiber.dispose().await.unwrap();
}

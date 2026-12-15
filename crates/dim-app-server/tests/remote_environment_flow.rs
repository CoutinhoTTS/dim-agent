use std::path::{Path, PathBuf};
use std::time::Duration;

use dim_agent_capabilities::environment::{
    EnvManifestPlugin, EnvironmentManifest, MountTarget, MountTargetError, SERVICE_FS_HOST,
    SERVICE_HOST_PLATFORM,
};
use dim_agent_capabilities::file_storage::{FileStoragePlugin, ReadReply};
use dim_agent_capabilities::host_platform::{HostPlatformPlugin, Os};
use dim_app_server::endpoint::{EndpointConfig, mount_endpoint_plugins, serve_channel};
use dim_app_server::environment::{
    EnvironmentError, ExecutionEnvironments, ExecutionEnvironmentsPlugin,
};
use dim_app_server::{ServerConfig, serve};
use rutis::Ctx;
use rutis::host::{CtxHost, FiberState, FiberView};
use rutis_bridge::channel::PeerId;
use rutis_bridge::session::{Value as SessionValue, settle};
use rutis_bridge::{LocalId, Session, memory};
use serde_json::{Value, json};
use uuid::Uuid;

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dim-remote-env-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    std::fs::canonicalize(&dir).expect("canonicalize scratch dir")
}

async fn wait_fiber_active(view: &FiberView) {
    let mut states = view.watch();
    let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
    loop {
        let snapshot = states.borrow_and_update().clone();
        match snapshot.state {
            FiberState::Active => return,
            FiberState::Failed => panic!("fiber failed: {:?}", snapshot.error),
            FiberState::Disposed => panic!("fiber disposed unexpectedly"),
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for fiber");
        tokio::select! {
            changed = states.changed() => {
                changed.expect("watch closed");
            }
            _ = tokio::time::sleep(remaining) => panic!("timed out waiting for fiber"),
        }
    }
}

fn kernel_root(id: &str) -> Ctx {
    let root = Ctx::root().expect("create root ctx");
    root.provide(LocalId(PeerId::new(id).expect("valid peer id")))
        .expect("provide LocalId");
    root
}

async fn spawn_remote_endpoint(
    kernel: &Ctx,
    name: &str,
    root_dir: &Path,
) -> (FiberView, tokio::task::JoinHandle<()>) {
    let (kernel_ch, remote_ch) = memory::pair();
    let config = EndpointConfig::remote(
        name,
        vec![root_dir.to_path_buf()],
        Some(root_dir.to_path_buf()),
    )
    .expect("valid endpoint config");
    let task = tokio::spawn(async move {
        serve_channel(config, remote_ch)
            .await
            .expect("remote endpoint exits cleanly");
    });
    let session = kernel.plugin(Session::new(kernel_ch));
    wait_fiber_active(&session).await;
    (session, task)
}

#[tokio::test]
async fn local_and_multiple_remote_environments_coexist_on_single_host_root() {
    let local_dir = scratch_dir("local");
    let worker_a_dir = scratch_dir("worker-a");
    let worker_b_dir = scratch_dir("worker-b");
    std::fs::write(local_dir.join("marker.txt"), "from-local").unwrap();
    std::fs::write(worker_a_dir.join("marker.txt"), "from-worker-a").unwrap();
    std::fs::write(worker_b_dir.join("marker.txt"), "from-worker-b").unwrap();

    let kernel = kernel_root("dim-kernel");
    let local_files = kernel.plugin(FileStoragePlugin::for_target(
        vec![local_dir.clone()],
        MountTarget::Local,
    ));
    wait_fiber_active(&local_files).await;
    let local_platform = kernel.plugin(HostPlatformPlugin::standalone(
        MountTarget::Local,
        Some(local_dir.clone()),
    ));
    wait_fiber_active(&local_platform).await;
    let local_manifest = kernel.plugin(EnvManifestPlugin::new(
        MountTarget::Local,
        EnvironmentManifest {
            target: MountTarget::Local.as_str().to_owned(),
            os: Os::CURRENT,
            arch: std::env::consts::ARCH.to_owned(),
            home: local_dir.to_string_lossy().into_owned(),
            roots: vec![local_dir.to_string_lossy().into_owned()],
            services: vec![SERVICE_FS_HOST.into(), SERVICE_HOST_PLATFORM.into()],
        },
    ));
    wait_fiber_active(&local_manifest).await;
    let envs_view = kernel.plugin(ExecutionEnvironmentsPlugin::standalone());
    wait_fiber_active(&envs_view).await;
    let envs = kernel
        .get::<ExecutionEnvironments>()
        .expect("ExecutionEnvironments registered");

    let target_a = MountTarget::remote("worker-a").unwrap();
    let target_b = MountTarget::remote("worker-b").unwrap();

    let (session_a, task_a) = spawn_remote_endpoint(&kernel, "worker-a", &worker_a_dir).await;
    let (session_b, task_b) = spawn_remote_endpoint(&kernel, "worker-b", &worker_b_dir).await;

    let snap_a = envs
        .wait_target(
            &target_a,
            &[SERVICE_FS_HOST, SERVICE_HOST_PLATFORM],
            WAIT_TIMEOUT,
        )
        .await
        .expect("worker-a mounted");
    let snap_b = envs
        .wait_target(
            &target_b,
            &[SERVICE_FS_HOST, SERVICE_HOST_PLATFORM],
            WAIT_TIMEOUT,
        )
        .await
        .expect("worker-b mounted");
    assert_eq!(snap_a.manifest.as_ref().unwrap().target, target_a.as_str());
    assert_eq!(snap_b.manifest.as_ref().unwrap().target, target_b.as_str());

    let list = envs.list().await;
    let targets: Vec<MountTarget> = list.iter().map(|entry| entry.target.clone()).collect();
    assert_eq!(
        targets,
        vec![MountTarget::Local, target_a.clone(), target_b.clone()]
    );

    for (target, expected_dir, expected_content) in [
        (&MountTarget::Local, &local_dir, "from-local"),
        (&target_a, &worker_a_dir, "from-worker-a"),
        (&target_b, &worker_b_dir, "from-worker-b"),
    ] {
        let root_reply: Value = envs
            .call(target, SERVICE_FS_HOST, "rootPath", (json!({ "root": 0 }),))
            .await
            .expect("rootPath call");
        assert_eq!(
            PathBuf::from(root_reply["path"].as_str().unwrap()),
            *expected_dir
        );

        let file_path = expected_dir.join("marker.txt");
        let read_reply: ReadReply = envs
            .call(
                target,
                SERVICE_FS_HOST,
                "read",
                (json!({ "path": file_path.to_string_lossy() }),),
            )
            .await
            .expect("read call");
        let bytes = read_reply.data.expect("file bytes").decode().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), expected_content);

        let info: Value = envs
            .call(target, SERVICE_HOST_PLATFORM, "info", ())
            .await
            .expect("hostPlatform.info call");
        assert_eq!(PathBuf::from(info["home"].as_str().unwrap()), *expected_dir);
    }

    let created_dir = worker_a_dir.join("nested");
    envs.call::<Value>(
        &target_a,
        SERVICE_FS_HOST,
        "createDirectory",
        (json!({ "path": created_dir.to_string_lossy() }),),
    )
    .await
    .expect("createDirectory on worker-a");
    let child_dir = created_dir.join("sub");
    envs.call::<Value>(
        &target_a,
        SERVICE_FS_HOST,
        "createDirectory",
        (json!({ "path": child_dir.to_string_lossy() }),),
    )
    .await
    .expect("createDirectory child on worker-a");
    let listing: Value = envs
        .call(
            &target_a,
            SERVICE_FS_HOST,
            "list",
            (json!({ "path": created_dir.to_string_lossy() }),),
        )
        .await
        .expect("list on worker-a");
    assert!(
        listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "sub")
    );

    let platform_a = envs
        .resolve(&target_a, SERVICE_HOST_PLATFORM)
        .expect("hostPlatform@worker-a dispatch");
    let out_dir = worker_a_dir.join("cmd-out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let cancel = {
        let pending = SessionValue::future(std::future::pending::<
            Result<SessionValue, rutis_bridge::session::Error>,
        >());
        SessionValue::callback(move |_| Ok(pending.clone()))
    };
    let spawn_reply = settle(
        platform_a
            .invoke(
                "spawn",
                SessionValue::List(vec![
                    json!({
                        "taskId": "remote-echo",
                        "command": "pwd",
                        "cwd": worker_a_dir.to_string_lossy(),
                        "workspace": worker_a_dir.to_string_lossy(),
                        "roots": [],
                        "outputDir": out_dir.to_string_lossy(),
                        "timeoutMs": 10000
                    })
                    .into(),
                    cancel,
                ]),
            )
            .expect("invoke spawn"),
    )
    .await
    .expect("spawn settles")
    .json()
    .expect("spawn json");
    assert_eq!(spawn_reply["taskId"], json!("remote-echo"));

    let wait_cancel = {
        let pending = SessionValue::future(std::future::pending::<
            Result<SessionValue, rutis_bridge::session::Error>,
        >());
        SessionValue::callback(move |_| Ok(pending.clone()))
    };
    let wait_reply = settle(
        platform_a
            .invoke(
                "wait",
                SessionValue::List(vec![json!({ "taskId": "remote-echo" }).into(), wait_cancel]),
            )
            .expect("invoke wait"),
    )
    .await
    .expect("wait settles")
    .json()
    .expect("wait json");
    assert_eq!(wait_reply["status"], json!("exited"));

    let output_reply: Value = envs
        .call(
            &target_a,
            SERVICE_HOST_PLATFORM,
            "output",
            (json!({ "taskId": "remote-echo", "limit": 1024 }),),
        )
        .await
        .expect("output call");
    let pwd_text = output_reply["text"].as_str().unwrap_or("").trim();
    assert_eq!(PathBuf::from(pwd_text), worker_a_dir);
    let _: Value = envs
        .call(
            &target_a,
            SERVICE_HOST_PLATFORM,
            "settle",
            (json!({ "taskId": "remote-echo" }),),
        )
        .await
        .expect("settle call");

    session_a.dispose().await.expect("dispose worker-a session");
    task_a.await.expect("worker-a task joined");
    envs.wait_removed(&target_a, WAIT_TIMEOUT)
        .await
        .expect("worker-a removed from directory");

    assert!(!envs.has_target(&target_a));
    assert!(envs.has_target(&MountTarget::Local));
    assert!(envs.has_target(&target_b));
    let missing_err = envs
        .call::<Value>(&target_a, SERVICE_HOST_PLATFORM, "info", ())
        .await
        .unwrap_err();
    assert!(matches!(
        missing_err,
        EnvironmentError::TargetNotMounted { .. }
    ));

    let still_b: Value = envs
        .call(&target_b, SERVICE_HOST_PLATFORM, "info", ())
        .await
        .expect("worker-b still callable after worker-a disconnects");
    assert_eq!(
        PathBuf::from(still_b["home"].as_str().unwrap()),
        worker_b_dir
    );

    session_b.dispose().await.expect("dispose worker-b session");
    task_b.await.expect("worker-b task joined");
    envs_view.dispose().await.unwrap();
    local_manifest.dispose().await.unwrap();
    local_platform.dispose().await.unwrap();
    local_files.dispose().await.unwrap();
    let _ = kernel.dispose_self();
    let _ = std::fs::remove_dir_all(&local_dir);
    let _ = std::fs::remove_dir_all(&worker_a_dir);
    let _ = std::fs::remove_dir_all(&worker_b_dir);
}

#[tokio::test]
async fn running_app_server_lists_local_and_mounted_remote_environments() {
    let home = scratch_dir("server-home");
    let remote_dir = scratch_dir("server-remote");
    let config = ServerConfig {
        product_home: Some(home.clone()),
        target_home: Some(home.join("rust")),
        platform_home: Some(home.clone()),
        websocket_address: Some(([127, 0, 0, 1], 0).into()),
        startup_timeout: Duration::from_secs(30),
        ..ServerConfig::default()
    };

    let builder = dim_agent_runtime::AgentBuilder::new(dim_agent_runtime::AgentConfig::default());
    let server = serve(builder, config).await.expect("start app server");
    let envs = server
        .service::<ExecutionEnvironments>()
        .expect("ExecutionEnvironments registered on server");

    envs.wait_target(
        &MountTarget::Local,
        &[SERVICE_FS_HOST, SERVICE_HOST_PLATFORM],
        WAIT_TIMEOUT,
    )
    .await
    .expect("local environment mounted on app server");

    let (session, task) = spawn_remote_endpoint(server.root(), "remote-box", &remote_dir).await;
    let remote_target = MountTarget::remote("remote-box").unwrap();
    envs.wait_target(
        &remote_target,
        &[SERVICE_FS_HOST, SERVICE_HOST_PLATFORM],
        WAIT_TIMEOUT,
    )
    .await
    .expect("remote-box mounted on app server");

    let listed = envs.list().await;
    assert!(
        listed
            .iter()
            .any(|entry| entry.target == MountTarget::Local)
    );
    assert!(listed.iter().any(|entry| entry.target == remote_target));

    session.dispose().await.unwrap();
    task.await.unwrap();
    server.shutdown();
    server.join().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&remote_dir);
}

#[tokio::test]
async fn endpoint_config_and_mount_validate_target_names_and_isolate_unqualified_services() {
    let dir = scratch_dir("validate");
    assert!(matches!(
        MountTarget::remote("local"),
        Err(MountTargetError::ReservedLocal(_))
    ));
    assert!(matches!(
        MountTarget::remote("BadName"),
        Err(MountTargetError::InvalidCharacters(_))
    ));
    assert!(matches!(
        MountTarget::remote(""),
        Err(MountTargetError::Empty)
    ));

    let root = kernel_root("ep-check");
    let config = EndpointConfig::remote("ep-check", vec![dir.clone()], Some(dir.clone())).unwrap();
    let mounted = mount_endpoint_plugins(&root, &config).await.unwrap();

    assert!(
        root.get_at::<dyn rutis_bridge::session::HostDispatch>(&rutis_bridge::session::host_key(
            SERVICE_FS_HOST
        ))
        .is_none()
    );
    assert!(
        root.get_at::<dyn rutis_bridge::session::HostDispatch>(&rutis_bridge::session::host_key(
            SERVICE_HOST_PLATFORM
        ))
        .is_none()
    );
    assert!(
        root.get_at::<dyn rutis_bridge::session::HostDispatch>(&rutis_bridge::session::host_key(
            "fsHost@ep-check"
        ))
        .is_some()
    );
    assert!(
        root.get_at::<dyn rutis_bridge::session::HostDispatch>(&rutis_bridge::session::host_key(
            "hostPlatform@ep-check"
        ))
        .is_some()
    );
    assert!(
        root.get_at::<dyn rutis_bridge::session::HostDispatch>(&rutis_bridge::session::host_key(
            "env@ep-check"
        ))
        .is_some()
    );

    mounted.dispose().await;
    let _ = root.dispose_self();
    let _ = std::fs::remove_dir_all(&dir);
}

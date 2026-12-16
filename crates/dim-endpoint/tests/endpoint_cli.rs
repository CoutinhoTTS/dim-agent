use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use dim_agent_capabilities::environment::{EnvironmentManifest, MountTarget, SERVICE_FS_HOST};
use dim_agent_capabilities::file_storage::ReadReply;
use rutis::Ctx;
use rutis::host::{CtxHost, FiberState};
use rutis_bridge::channel::{Close, Closer, PeerId};
use rutis_bridge::session::{HostDispatch, call_service, host_key};
use rutis_bridge::{LocalId, Session, pipe};
use serde_json::json;
use uuid::Uuid;

const WAIT_TIMEOUT: Duration = Duration::from_secs(15);

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dim-endpoint-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    std::fs::canonicalize(&dir).expect("canonicalize scratch dir")
}

struct ChildCloser {
    stdin: Arc<std::sync::Mutex<Option<std::process::ChildStdin>>>,
}

impl Closer for ChildCloser {
    fn close(&self, _: Close) {
        let _ = self.stdin.lock().unwrap().take();
    }
}

struct SharedStdin(Arc<std::sync::Mutex<Option<std::process::ChildStdin>>>);

impl std::io::Write for SharedStdin {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.0.lock().unwrap();
        match guard.as_mut() {
            Some(stdin) => stdin.write(buf),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stdin closed",
            )),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self.0.lock().unwrap();
        match guard.as_mut() {
            Some(stdin) => stdin.flush(),
            None => Ok(()),
        }
    }
}

#[test]
fn version_flag_prints_endpoint_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_dim-endpoint"))
        .arg("--version")
        .output()
        .expect("run dim-endpoint --version");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        format!("dim-endpoint {}", env!("CARGO_PKG_VERSION"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn standalone_binary_serves_stdio_with_and_without_endpoint_subcommand() {
    for (idx, with_subcommand) in [false, true].into_iter().enumerate() {
        let dir = scratch_dir(&format!("cli-{idx}"));
        let sample_path = dir.join("note.txt");
        let expected_body = format!("payload-{idx}");
        std::fs::write(&sample_path, &expected_body).unwrap();

        let target_name = format!("leaf-{idx}");
        let target = MountTarget::remote(&target_name).unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_dim-endpoint"));
        if with_subcommand {
            command.arg("endpoint");
        }
        let mut child = command
            .args([
                "--stdio",
                "--name",
                &target_name,
                "--root",
                &dir.to_string_lossy(),
                "--home",
                &dir.to_string_lossy(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dim-endpoint");

        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let closer_stdin = Arc::new(std::sync::Mutex::new(Some(stdin)));
        let closer = Arc::new(ChildCloser {
            stdin: closer_stdin.clone(),
        });
        let writer = SharedStdin(closer_stdin.clone());
        let channel = pipe::framed(stdout, writer, closer);

        let root = Ctx::root().expect("create host root");
        root.provide(LocalId(PeerId::new("host").unwrap())).unwrap();
        let session = root.plugin(Session::new(channel));

        let manifest_key = host_key(&target.manifest_name());
        let fs_key = host_key(&target.service_name(SERVICE_FS_HOST));
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            if root.get_at::<dyn HostDispatch>(&manifest_key).is_some()
                && root.get_at::<dyn HostDispatch>(&fs_key).is_some()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for dim-endpoint services (with_subcommand={with_subcommand})"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let manifest: EnvironmentManifest =
            call_service(&root, &target.manifest_name(), "describe", ())
                .await
                .expect("describe remote manifest");
        assert_eq!(manifest.target, target_name);
        assert_eq!(PathBuf::from(&manifest.home), dir);

        let read: ReadReply = call_service(
            &root,
            &target.service_name(SERVICE_FS_HOST),
            "read",
            (json!({ "path": sample_path.to_string_lossy() }),),
        )
        .await
        .expect("read remote file via dim-endpoint");
        assert_eq!(
            String::from_utf8(read.data.unwrap().decode().unwrap()).unwrap(),
            expected_body
        );

        let _ = closer_stdin.lock().unwrap().take();
        let _ = session.dispose().await;
        assert!(matches!(
            session.watch().borrow().state,
            FiberState::Disposed | FiberState::Failed
        ));

        let exit_deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait().expect("poll child exit") {
                assert!(status.success(), "dim-endpoint exited with {status}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < exit_deadline,
                "dim-endpoint failed to exit after stdin EOF"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let _ = root.dispose_self();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

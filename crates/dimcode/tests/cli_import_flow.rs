#![cfg(unix)]

use dim_agent_capabilities::defaults;
use dim_agent_runtime::{AgentBuilder, AgentConfig};
use dim_agent_types::ROOT_BRANCH_ID;
use dim_app_server::{ServerConfig, serve};
use dim_client::{Client, ConnectionConfig, Server};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const EXPORT: &str = r#"[{
  "id":"chat-1", "title":"Reiskocher",
  "chat":{"history":{"currentId":"m2","messages":{
    "m1":{"id":"m1","role":"user","content":"Welcher Reis?","timestamp":1700000000},
    "m2":{"id":"m2","parentId":"m1","role":"assistant","timestamp":1700000001,"output":[
      {"type":"reasoning","content":[{"type":"output_text","text":"Erst nachsehen."}]},
      {"type":"function_call","id":"c1","call_id":"c1","name":"lookup","arguments":"{}","status":"completed"},
      {"type":"function_call_output","id":"f1","call_id":"c1","output":[{"type":"input_text","text":"Gefunden."}],"status":"completed"},
      {"type":"message","content":[{"type":"output_text","text":"Nimm den hier."}]}
    ]}
  }}}
}]"#;

#[tokio::test]
async fn offline_import_is_idempotent_and_restorable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.join("home");
    let database = home.join("rust/dimcode.sqlite");
    let workspace = root.join("work");
    let export = root.join("export.json");
    let import = |cwd: &Path| {
        Command::new(env!("CARGO_BIN_EXE_dimcode"))
            .env("HOME", root)
            .env("DIMCODE_HOME", &home)
            .env("DIMCODE_UPDATE_CHECK", "0")
            .arg("--home")
            .arg(&home)
            .args(["import", "openwebui"])
            .arg(&export)
            .arg(cwd)
            .output()
            .unwrap()
    };
    fs::write(&export, EXPORT).unwrap();
    for cwd in [Path::new("relative"), &workspace] {
        let output = import(cwd);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("absolute"));
        assert!(!database.exists());
    }
    fs::create_dir(&workspace).unwrap();
    let mut chats: Vec<Value> = serde_json::from_str(EXPORT).unwrap();
    let mut unsupported = chats[0].clone();
    unsupported["id"] = json!("chat-with-file");
    unsupported["chat"]["history"]["messages"]["m1"]["files"] = json!([{"name": "photo.png"}]);
    chats.push(unsupported);
    fs::write(&export, serde_json::to_vec(&chats).unwrap()).unwrap();
    let rejected = import(&workspace);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("chat-with-file"));
    assert!(!database.exists(), "parse the whole export before writing");
    fs::write(&export, EXPORT).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&workspace, &alias).unwrap();
    for outcome in ["Imported", "AlreadyImported", "Conflict"] {
        if outcome == "Conflict" {
            fs::write(&export, EXPORT.replace("Reiskocher", "Changed")).unwrap();
        }
        let output = import(if outcome == "Imported" {
            &alias
        } else {
            &workspace
        });
        assert_eq!(
            output.status.code(),
            Some(if outcome == "Conflict" { 2 } else { 0 }),
            "{output:?}"
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("chat-1\t{outcome}")
        );
    }
    let stored = Connection::open(&database).unwrap();
    let (session, config, title, origin): (String, String, String, String) = stored.query_row(
        "SELECT session_id,config,title,origin FROM agent_sessions JOIN session_metadata USING(session_id)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&config).unwrap()["cwd"],
        json!(workspace.canonicalize().unwrap())
    );
    assert_eq!(title, "Reiskocher");
    assert_eq!(origin, "unknown");
    let provenance: i64 = stored
        .query_row(
            "SELECT COUNT(*) FROM timeline_events WHERE kind='import/imported'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provenance, 1);
    drop(stored);

    let real = home.join("history.db");
    fs::rename(&database, &real).unwrap();
    std::os::unix::fs::symlink(&real, &database).unwrap();
    let mut builder = AgentBuilder::new(AgentConfig::default());
    defaults::install(&mut builder);
    defaults::mock_hosts(&mut builder);
    let server = serve(
        builder,
        ServerConfig {
            database_path: Some(real),
            product_home: Some(home.clone()),
            unix_path: Some(root.join("native.sock")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut client = Client::connect(&ConnectionConfig {
        endpoint: server.unix_path.clone().unwrap(),
        server: Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "transcript-import-test",
        protocol_version: dim_app_server::protocol::PROTOCOL_VERSION,
    })
    .await
    .unwrap();
    fs::write(&export, EXPORT.replace("chat-1", "chat-2")).unwrap();
    let busy = import(&workspace);
    assert!(!busy.status.success(), "{busy:?}");
    let page: Value = client.typed("session.catalog", json!({})).await.unwrap();
    let sessions = page["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["sessionId"], session);
    client
        .typed::<Value>("session.attach", json!({"sessionId": session}))
        .await
        .unwrap();
    let history: Value = client
        .typed(
            "session.history",
            json!({"sessionId": session, "branchId": ROOT_BRANCH_ID}),
        )
        .await
        .unwrap();
    let mut events = history["events"].as_array().unwrap().iter();
    for (domain, name) in [
        ("input", "message"),
        ("step", "thinking"),
        ("step", "tool-use"),
        ("step", "tool-result"),
        ("step", "text"),
        ("context", "compaction"),
    ] {
        assert!(
            events.any(|event| event["type"] == domain && event["name"] == name),
            "{domain}/{name} missing or out of order in {history}"
        );
    }
    assert!(history.to_string().contains("Nimm den hier."));
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
    let cutover = database.with_extension("sqlite.migrate-commit");
    fs::write(&cutover, b"pending").unwrap();
    let interrupted = import(&workspace);
    assert!(!interrupted.status.success(), "{interrupted:?}");
    fs::remove_file(cutover).unwrap();
    let counts: (i64, i64) = Connection::open(&database)
        .unwrap()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM agent_sessions),
                    (SELECT COUNT(*) FROM settings_documents WHERE source LIKE 'migration/session/%')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1));
    let retry = import(&workspace);
    assert!(retry.status.success(), "{retry:?}");
    assert_eq!(
        String::from_utf8(retry.stdout).unwrap().trim(),
        "chat-2\tImported"
    );
}

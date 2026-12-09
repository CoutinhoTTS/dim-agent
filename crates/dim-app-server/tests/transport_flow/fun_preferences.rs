//! A configured (Fun) catalog answers a model preference it declares.
//!
//! Fun's `providers.json` carries each model's capability and reasoning
//! declarations, so a preference-only `session.model.update` — the update a
//! reasoning picker sends — must be applied from them instead of refused for
//! "no catalog with capability declarations". An effort the declaration does
//! not offer is still refused, and a clear returns to the model's own value.
use super::*;
use dim_agent_runtime::SessionConfig;
use dim_agent_types::ModelSelection;
use dim_provider_fun::{FunCatalog, FunCatalogState, Snapshot};

/// The Fun catalog Fun itself writes: one openai-compatible model that
/// declares tools and two reasoning efforts.
fn fun_catalog() -> Arc<FunCatalogState> {
    let snapshot: Snapshot = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "defaultModel": {"providerId": "local", "modelId": "main"},
        "providers": [{
            "id": "local",
            "label": "Local",
            "capabilityRevision": 1,
            "protocol": "openai-compatible",
            "baseUrl": "http://127.0.0.1:1/v1",
            "models": [{
                "id": "main",
                "contextWindow": 128000,
                "maxOutputTokens": 16384,
                "config": {"maxTokens": 16384},
                "capabilities": {"toolCalling": true, "reasoning": true, "vision": false},
                "reasoning": {"effortOptions": ["low", "high"]}
            }]
        }]
    }))
    .unwrap();
    Arc::new(FunCatalogState::new(
        FunCatalog::from_snapshot(snapshot).unwrap(),
    ))
}

/// The reasoning effort `session.model.get` reads for the adopted model.
async fn adopted_effort(client: &mut Client, session: &str) -> Option<String> {
    let reply = client
        .rpc(
            "session.model.get",
            json!({"sessionId":session,"branchId":"main"}),
        )
        .await;
    assert_ok(&reply);
    reply["result"]["configuration"]["modelPreferences"]["reasoningEffort"]
        .as_str()
        .map(str::to_owned)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configured_catalog_applies_the_reasoning_it_declares() {
    let home = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("dim-fun-preferences-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let server = launch(
        Arc::new(MockTools),
        ServerConfig {
            fun_catalog: Some(fun_catalog()),
            target_home: Some(home.clone()),
            session_defaults: SessionConfig {
                model: ModelSelection {
                    provider_id: "local".into(),
                    model_id: "main".into(),
                    capability_snapshot: None,
                    config: None,
                    metadata: None,
                },
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let mut client = Client::new_version(&server, false, 3).await;
    let created = client
        .rpc("session.create", json!({"cwd": std::env::temp_dir()}))
        .await;
    assert_ok(&created);
    let id = created["result"]["sessionId"].as_str().unwrap().to_owned();

    // Adopting the model is what publishes a capability snapshot; the
    // preference-only update below then patches that adoption.
    let adopted = client
        .rpc(
            "session.model.update",
            json!({"sessionId":id,"branchId":"main","providerId":"local","modelId":"main"}),
        )
        .await;
    assert_ok(&adopted);

    // The adoption carries the declaration, so the picker offers the two
    // efforts rather than nothing.
    let read = client
        .rpc(
            "session.model.get",
            json!({"sessionId":id,"branchId":"main"}),
        )
        .await;
    assert_ok(&read);
    assert_eq!(
        read["result"]["configuration"]["capabilitySnapshot"]["reasoning"]["effortOptions"],
        json!(["low", "high"]),
        "{read}"
    );

    // The update a reasoning picker sends: no model ids, only the effort.
    let set = client
        .rpc(
            "session.model.update",
            json!({"sessionId":id,"branchId":"main","modelPreferences":{"reasoningEffort":"high"}}),
        )
        .await;
    assert_ok(&set);
    assert_eq!(
        set["result"]["model"]["providerId"], "local",
        "the adopted model is kept: {set}"
    );
    assert_eq!(
        adopted_effort(&mut client, &id).await.as_deref(),
        Some("high")
    );

    // An effort the declaration does not offer is still refused, by name.
    let refused = client
        .rpc(
            "session.model.update",
            json!({"sessionId":id,"branchId":"main","modelPreferences":{"reasoningEffort":"ultra"}}),
        )
        .await;
    // An effort outside the declaration is the client's mistake, not a
    // provider failure: invalid params, with the model's own reason.
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not supported")),
        "{refused}"
    );

    // Clearing returns to the model's own value, which declares none.
    let cleared = client
        .rpc(
            "session.model.update",
            json!({"sessionId":id,"branchId":"main","modelPreferences":{"reasoningEffort":{"action":"clear"}}}),
        )
        .await;
    assert_ok(&cleared);
    assert_eq!(adopted_effort(&mut client, &id).await, None);

    server.shutdown();
    server.join().await.unwrap();
    let _ = std::fs::remove_dir_all(home);
}

/// A catalog that declares nothing still adopts models, and still refuses a
/// preference instead of guessing a mapping for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalog_without_declarations_refuses_a_preference() {
    let home = std::fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("dim-fun-bare-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let snapshot: Snapshot = serde_json::from_value(json!({
        "version": 1,
        "revision": 1,
        "defaultModel": {"providerId": "local", "modelId": "main"},
        "providers": [{
            "id": "local",
            "protocol": "openai-compatible",
            "baseUrl": "http://127.0.0.1:1/v1",
            // Revision 0 is the original capabilities-only contract.
            "models": [{
                "id": "main",
                "contextWindow": 128000,
                "maxOutputTokens": 16384
            }]
        }]
    }))
    .unwrap();
    let server = launch(
        Arc::new(MockTools),
        ServerConfig {
            fun_catalog: Some(Arc::new(FunCatalogState::new(
                FunCatalog::from_snapshot(snapshot).unwrap(),
            ))),
            target_home: Some(home.clone()),
            session_defaults: SessionConfig {
                model: ModelSelection {
                    provider_id: "local".into(),
                    model_id: "main".into(),
                    capability_snapshot: None,
                    config: None,
                    metadata: None,
                },
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let mut client = Client::new_version(&server, false, 3).await;
    let created = client
        .rpc("session.create", json!({"cwd": std::env::temp_dir()}))
        .await;
    assert_ok(&created);
    let id = created["result"]["sessionId"].as_str().unwrap().to_owned();

    // The model itself is adoptable; only the preference is refused.
    let adopted = client
        .rpc(
            "session.model.update",
            json!({"sessionId":id,"branchId":"main","providerId":"local","modelId":"main"}),
        )
        .await;
    assert_ok(&adopted);

    let refused = client
        .rpc(
            "session.model.update",
            json!({"sessionId":id,"branchId":"main","modelPreferences":{"reasoningEffort":"high"}}),
        )
        .await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("does not support reasoning")),
        "{refused}"
    );

    // The adopted model is untouched by the refusal: a Session that never
    // took a preference still reads its own declared configuration.
    let read = client
        .rpc(
            "session.model.get",
            json!({"sessionId":id,"branchId":"main"}),
        )
        .await;
    assert_eq!(
        read["result"]["configuration"]["model"]["modelId"], "main",
        "{read}"
    );

    server.shutdown();
    server.join().await.unwrap();
    let _ = std::fs::remove_dir_all(home);
}

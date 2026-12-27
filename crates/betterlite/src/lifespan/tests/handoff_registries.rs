use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_server_mcp::mcp::backfills::IssuerBackfillTable as _;

use super::handoff_support::{Extra, HandoffSetup, PLAIN, start_handoff};
use crate::db_object_sync::mcp::McpDatabase;

const PROMPT_CONFIG: &str = "general_settings:\n  master_key: sk-test\nprompts:\n  - prompt_id: greeting\n    litellm_params:\n      prompt_integration: dotprompt\n";

const VECTOR_CONFIG: &str = "general_settings:\n  master_key: sk-test\nvector_store_registry:\n  - vector_store_name: docs\n    litellm_params:\n      vector_store_id: vs-1\n      custom_llm_provider: openai\n";

const CUSTOM_PROVIDER_CONFIG: &str = "general_settings:\n  master_key: sk-test\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: json.JSONDecoder}\n";

#[tokio::test]
async fn handoff_prompts_reach_started() {
    let with_prompt = HandoffSetup {
        config: PROMPT_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_prompt).await;
    let started = handoff.started();
    let prompts = started.prompts.read().await;
    assert!(
        prompts
            .in_memory_prompts
            .contains_key("greeting::development")
    );
    drop(prompts);
    let handed = started.outputs().callbacks;
    assert!(Arc::ptr_eq(&handed, &started.callbacks));
    drop(handed);
    let manager = "CustomPromptManagement";
    let listed = started
        .callbacks
        .read()
        .unwrap()
        .list_identities(CallbackList::Callbacks)
        .iter()
        .any(|identity| identity.class_name == manager);
    assert!(listed);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_vector_stores_are_one() {
    let with_store = HandoffSetup {
        config: VECTOR_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_store).await;
    let started = handoff.started();
    let object_sync = &started.config_sync.object_sync.vector_stores;
    assert!(Arc::ptr_eq(&started.vector_stores, object_sync));
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(&started.vector_stores, &outputs.vector_stores));
    drop(outputs);
    let ids: Vec<Option<String>> = started
        .vector_stores
        .stores
        .read()
        .unwrap()
        .as_ref()
        .unwrap()
        .stores
        .iter()
        .map(|store| store.vector_store_id.clone())
        .collect();
    assert_eq!(ids, vec![Some("vs-1".to_owned())]);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_legacy_providers() {
    let with_handler = HandoffSetup {
        config: CUSTOM_PROVIDER_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_handler).await;
    let started = handoff.started();
    let legacy = &started.legacy_providers;
    let names: Vec<&str> = legacy
        .handlers
        .iter()
        .map(|(name, _hook)| name.as_str())
        .collect();
    assert_eq!(names, ["my-llm"]);
    assert_eq!(legacy.handler("my-llm").unwrap().value, "json.JSONDecoder");
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(legacy, &outputs.legacy_providers));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_mcp_registry() {
    let handoff = start_handoff(HandoffSetup {
        config: "general_settings:\n  master_key: sk-test\nmcp_servers:\n  docs: {url: https://docs.example.org/mcp, transport: http}\nlitellm_settings:\n  mcp_aliases: {help: docs}\n",
        extras: &[Extra::Database],
        ..PLAIN
    }).await;
    let started = handoff.started();
    let database = started.config_sync.object_sync.database.as_ref().unwrap();
    let registry = database.mcp().unwrap().registry();
    assert!(Arc::ptr_eq(registry, &started.mcp_registry));
    assert!(Arc::ptr_eq(registry, &started.outputs().mcp_registry));
    assert!(Arc::ptr_eq(
        &registry.parts.database.get().unwrap().writer,
        &started.database.as_ref().unwrap().store
    ));
    let held = registry.servers.read().await;
    let servers = held.get_registry();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].fields.alias.as_deref(), Some("help"));
    drop(held);
    handoff.stop().await;
}

const MCP_ROWS: &str = r#"
INSERT INTO "LiteLLM_MCPServerTable"
    (server_id, server_name, url, transport, auth_type, approval_status, issuer, authorization_url, updated_by)
VALUES
    ('public', 'docs', 'https://docs.example.org/mcp', 'http', NULL, 'active', NULL, NULL, NULL),
    ('flow', 'flow', 'https://login.example.org', 'http', 'oauth2', 'draft', NULL, NULL, NULL),
    ('stamp', 'stamp', 'https://login.example.org', 'http', 'oauth_delegate', 'draft', 'https://login.example.org', 'https://login.example.org/auth', 'mcp_oauth_discovery'),
    ('pin', 'pin', 'https://login.example.org', 'http', 'oauth2', 'draft', 'https://login.example.org', 'https://login.example.org/auth', 'mcp_oauth_discovery');
INSERT INTO "LiteLLM_MCPServerTable"
    (server_id, server_name, url, transport, auth_type, approval_status)
VALUES ('ambiguous', 'ambiguous', 'https://login.example.org', 'http', 'oauth2', 'draft');
UPDATE "LiteLLM_MCPServerTable"
    SET credentials = '{"client_id":"test","client_secret":"example"}', token_url = 'https://login.example.org/token'
    WHERE server_id IN ('flow', 'ambiguous');
INSERT INTO "LiteLLM_MCPUserCredentials" (id, user_id, server_id, credential_b64)
VALUES ('oauth', 'user', 'flow', encode('{"type":"oauth2"}'::bytea, 'base64')),
       ('key', 'user', 'ambiguous', encode('plain-key'::bytea, 'base64'));
"#;

#[tokio::test]
async fn mcp_db_backfill_and_reload() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    let database = &started.database.as_ref().unwrap().store;
    let session = database.session().await.unwrap();
    session.batch_execute(MCP_ROWS).await.unwrap();
    drop(session);
    let sync = &started.config_sync.object_sync;
    sync.reload_mcp_servers_from_db().await;
    let held = started.mcp_registry.servers.read().await;
    let servers = held.get_registry();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].fields.server_id, "public");
    assert_eq!(servers[0].fields.access_groups, Some(Vec::new()));
    drop(held);
    assert_eq!(
        backfill_results(database).await,
        [
            "ambiguous",
            "flow",
            "pin:mcp_oauth_discovery:https://login.example.org",
            "stamp:mcp_oauth_discovery:https://login.example.org"
        ]
    );
    sync.init_mcp_servers_from_db().await;
    assert_eq!(
        backfill_results(database).await,
        [
            "ambiguous",
            "flow:oauth2_flow_backfill:authorization_code",
            "pin:oauth2_flow_backfill:authorization_code:https://login.example.org",
            "stamp:mcp_oauth_issuer_stamp_backfill"
        ]
    );
    handoff.stop().await;
}

async fn backfill_results(database: &PostgresStore) -> Vec<String> {
    let query = r#"SELECT concat_ws(':', server_id, updated_by, oauth2_flow, issuer)
        FROM "LiteLLM_MCPServerTable" WHERE server_id <> 'public' ORDER BY server_id"#;
    let session = database.session().await.unwrap();
    session
        .query(query, &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect()
}

#[tokio::test]
async fn mcp_db_preserves_a_new_admin_pin() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    let database = McpDatabase {
        registry: Arc::clone(&started.mcp_registry),
        store: Arc::clone(&started.database.as_ref().unwrap().store),
    };
    let session = database.store.session().await.unwrap();
    session.batch_execute(MCP_ROWS).await.unwrap();
    let targets = database.discovery_stamped_rows().await.unwrap();
    assert!(targets.iter().any(|row| row.server_id == "stamp"));
    session
        .batch_execute(
            r#"UPDATE "LiteLLM_MCPServerTable"
        SET issuer = 'https://admin.example.org', updated_by = 'admin' WHERE server_id = 'stamp'"#,
        )
        .await
        .unwrap();
    drop(session);
    database.clear_issuer("stamp").await.unwrap_err();
    let rows = backfill_results(&database.store).await;
    assert!(
        rows.iter()
            .any(|row| row == "stamp:admin:https://admin.example.org")
    );
    drop(database);
    handoff.stop().await;
}

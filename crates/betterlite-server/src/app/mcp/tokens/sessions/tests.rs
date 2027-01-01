#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::user_roles::UserRole;
use betterlite_cache::configuration::cache::Backend;
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::registry::resolution::ServerAccessCheck as _;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::ui_session::{SessionReadError, UiSessionError};
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_server_guardrails::failure_hook::ports::Clock as _;
use betterlite_server_management::management_effects::wrapper::SystemClock;
use betterlite_server_mcp::mcp::oauth_sessions::redis_copy::write_redis_copy;
use betterlite_server_ops::cache_routes::live::LiveCache;
use chrono::Utc;
use secrecy::SecretString;
use tokio::task::JoinSet;

use super::{SessionAccess, redis_backend};
use crate::app::inference::response_cache::tests::{cache_over, memory_cache};
use crate::app::mcp::state::McpState;
use crate::app::mcp::tokens::redis::tests::fake_cache;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

#[tokio::test]
async fn local_response_cache_keeps_sessions_process_local() {
    let before = Utc::now();
    let now = SystemClock.now();
    assert!(now >= before && now <= Utc::now());
    let state = state_for(&empty_config());
    assert!(redis_backend(&state.shared).is_none());
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
    assert!(redis_backend(&state.shared).is_none());
    let mcp = McpState::shared(&state);
    let server: MCPServer =
        serde_json::from_str(r#"{"server_id":"draft","name":"Demo","transport":"http"}"#).unwrap();
    let local = mcp.tokens.sessions.cache_local(server, 60);
    write_redis_copy(&mcp.tokens.sessions, &local, 60).await;
    let second = McpState::shared(&state);
    let store = &second.tokens.sessions;
    assert!(Arc::ptr_eq(&mcp.tokens.sessions, store));
    assert!(store.draft_as_server("draft").await.unwrap().is_none());
    let found = store
        .get_cached_temporary_server("draft")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.fields.server_id, "draft");
}

#[tokio::test]
async fn response_redis_gets_a_sealed_session_without_usage_redis() {
    let mut tasks = JoinSet::new();
    let (redis, commands) = fake_cache(&mut tasks).await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("cache-key"));
    let state = state_for(&config);
    let cache = cache_over(Backend::Redis(Box::new(redis)), LiteLlmCacheType::Redis);
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache,
        redis: RedisOverrides::default(),
    });
    let mcp = McpState::shared(&state);
    let server: MCPServer =
        serde_json::from_str(r#"{"server_id":"draft","name":"private-demo","transport":"http"}"#)
            .unwrap();
    write_redis_copy(&mcp.tokens.sessions, &server, 60).await;
    let history = commands.lock().unwrap();
    let write = history.iter().find(|call| call[0] == "SET").unwrap();
    assert!(write[1].ends_with("litellm:mcp:temporary_server:draft"));
    assert!(!write[2].contains("private-demo"));
}

#[tokio::test]
async fn saved_servers_use_live_access_and_missing_callers_fail_closed() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let registry = &mcp.core.registry;
    let config =
        serde_json::from_str(r#"{"docs":{"url":"https://docs.test/mcp","transport":"http"}}"#)
            .unwrap();
    registry
        .load_servers_from_config(&config, None)
        .await
        .unwrap();
    let id = registry.servers.read().await.get_registry()[0]
        .fields
        .server_id
        .clone();
    let admin = constructed_identity(None, Some(UserRole::ProxyAdmin), None).unwrap();
    let result = mcp
        .tokens
        .sessions
        .cached_temporary_server_or_404(&id, &admin, None, &registry.servers)
        .await
        .unwrap();
    assert_eq!(result.fields.server_id, id);
    let access = SessionAccess(Some(Arc::clone(
        &mcp.identity.callers.as_ref().unwrap().server_access,
    )));
    assert!(access.can_access(&admin, &id).await.unwrap());
    assert!(!access.can_access(&admin, "missing").await.unwrap());
    let error = SessionAccess(None)
        .can_access(&admin, &id)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        UiSessionError::Read(SessionReadError::Failed(_))
    ));
}

#[tokio::test]
async fn postgres_drafts_rebuild_as_temporary_servers() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("test-key"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let store = &mcp.tokens.sessions;
    let request: NewMCPServerRequest = serde_json::from_str(
        r#"{"server_id":"draft","url":"https://docs.test/sse","transport":"sse"}"#,
    )
    .unwrap();
    store
        .persist_draft(&request, "draft", "admin")
        .await
        .unwrap();
    let draft = store
        .get_cached_temporary_server("draft")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(draft.fields.server_id, "draft");
    let id = store
        .resolve_session_id(&request, &mcp.core.registry.servers)
        .await
        .unwrap();
    assert_ne!(id, "draft");
    drop(mcp);
    drop(state);
    db.close().await;
}

#![cfg(test)]

#[path = "reload_config_store_rows.rs"]
mod reload_config_store_rows;

use std::sync::{Arc, PoisonError};

use crate::db_config_overlay::tracebacks::TRACEBACKS_VARIABLE;
use crate::db_object_sync::settings_reloads::DatabaseSettingsReloads;
use crate::db_object_sync::settings_reloads::beta_headers::{
    BoundedBetaRows, config_client, statement,
};
use crate::db_object_sync::settings_reloads::evictor::CacheEvictor;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::reload_schedule::RELOAD_CONFIG_PARAM_NAME;
use betterlite_db::reload_schedule::store::ScheduleDeadlines;
use betterlite_db::table_ops::TableOpsError;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server::proxy_logging::state::{callbacks, install_semantic_filter};
use betterlite_server_ops::config_param_cache::CONFIG_CACHE_PREFIX;
use betterlite_server_ops::config_param_cache::store::TableConfigParamStore;
use betterlite_server_ops::db_settings_reload::ports::SemanticFilterReload as _;
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_server_ops::periodic_reloads::config_rows::{
    DatabaseReloadConfigRows, ReloadConfigRows as _,
};
use std::time::Duration;
use tokio::time::{sleep, timeout};

use super::support::{
    BETA_HEADERS_PARAM, FakeRuntime, Harness, beta_config, cipher, dual_cache, json, json_data,
    moment, sealed,
};
use crate::config_boot::test_support::capture_logs;

#[tokio::test]
async fn stored_beta_header_request_reloads_and_clears_its_flag() {
    let harness = Harness::start(None).await;
    let (logs, _guard) = capture_logs();
    harness
        .database()
        .seed_setting(
            BETA_HEADERS_PARAM,
            r#"{"interval_hours":5,"force_reload":true}"#,
        )
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_beta_headers().await;
    assert_eq!(harness.beta.calls(), 1);
    assert_eq!(
        harness.periodic_reloads.last_beta_headers_reload(),
        Some(moment(1))
    );
    assert_eq!(
        beta_config(harness.database()).await,
        Some(json_data(r#"{"force_reload":false,"interval_hours":5}"#))
    );
    let key = format!("{CONFIG_CACHE_PREFIX}{BETA_HEADERS_PARAM}");
    assert!(dual.async_get_cache(&key, false).await.is_none());
    reloads.reload_beta_headers().await;
    assert_eq!(harness.beta.calls(), 1);
    let text = logs.contents();
    assert!(text.contains("Anthropic beta headers reload triggered by force reload flag"));
    assert!(text.contains("Providers: 3"));
    harness.close().await;
}

#[tokio::test]
async fn a_malformed_beta_config_logs_without_reloading() {
    let harness = Harness::start(None).await;
    let (logs, _guard) = capture_logs();
    harness
        .database()
        .seed_setting(BETA_HEADERS_PARAM, r#"{"interval_hours":"two"}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_beta_headers().await;
    assert_eq!(harness.beta.calls(), 0);
    assert!(
        logs.contents()
            .contains("Error in _check_and_reload_anthropic_beta_headers:")
    );
    harness.close().await;
}

#[tokio::test]
async fn stored_sso_row_reaches_the_environment_overlay() {
    let harness = Harness::start(None).await;
    let cipher = cipher();
    let row = format!(
        r#"{{"google_client_id":"{}","role_mappings":"{}","ui_access_mode":"{}"}}"#,
        sealed(cipher.as_ref(), "google-id"),
        sealed(cipher.as_ref(), "roles"),
        sealed(cipher.as_ref(), "ui-access"),
    );
    harness.database().seed_sso(&row).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_sso_settings().await;
    let settings = harness.environment.lock().await;
    assert_eq!(
        settings.get("GOOGLE_CLIENT_ID").map(String::as_str),
        Some("google-id")
    );
    assert!(!settings.contains_key("ROLE_MAPPINGS"));
    assert!(!settings.contains_key("UI_ACCESS_MODE"));
    drop(settings);
    harness.close().await;
}

// another writer already set the variable; the SSO publish re-reads the live map, so the spend readers follow it
#[tokio::test]
async fn publish_environment_follows_tracebacks() {
    let harness = Harness::start(None).await;
    let cipher = cipher();
    let row = format!(
        r#"{{"google_client_id":"{}"}}"#,
        sealed(cipher.as_ref(), "google-id"),
    );
    harness.database().seed_sso(&row).await;
    let mut live = harness.environment.lock().await;
    live.insert(TRACEBACKS_VARIABLE.to_owned(), "true".to_owned());
    drop(live);
    let mut receiver = harness.tracebacks.subscribe();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_sso_settings().await;
    assert!(receiver.has_changed().unwrap());
    assert!(receiver.borrow_and_update().suppress);
    let published = harness.environment.lock().await;
    assert_eq!(
        published.get("GOOGLE_CLIENT_ID").map(String::as_str),
        Some("google-id")
    );
    drop(published);
    harness.close().await;
}

#[tokio::test]
async fn stored_vault_row_reaches_the_secret_manager() {
    let harness = Harness::start(None).await;
    let cipher = cipher();
    let config = format!(
        r#"{{"vault_addr":"https://vault.test","vault_token":"{}"}}"#,
        sealed(cipher.as_ref(), "vault-token")
    );
    harness
        .database()
        .seed_override("hashicorp_vault", &config)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_vault_config().await;
    let guard = reloads.reloader.lock().await;
    let settings = guard.environment.snapshot();
    assert_eq!(
        settings.values.get("HCP_VAULT_ADDR").map(String::as_str),
        Some("https://vault.test")
    );
    assert_eq!(
        settings.values.get("HCP_VAULT_TOKEN").map(String::as_str),
        Some("vault-token")
    );
    assert_eq!(
        guard.control.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    assert!(guard.state.vault_last_config.is_some());
    drop(guard);
    harness
        .database()
        .seed_override("hashicorp_vault", "null")
        .await;
    reloads.reload_vault_config().await;
    let cleared = reloads.reloader.lock().await;
    assert_eq!(cleared.control.active_manager(), None);
    assert!(cleared.state.vault_last_config.is_none());
    drop(cleared);
    harness.close().await;
}

#[tokio::test]
async fn stored_cyberark_row_reaches_the_secret_manager() {
    let harness = Harness::start(None).await;
    let lookup = harness.lookup.clone();
    let cipher = cipher();
    let config = format!(
        r#"{{"cyberark_api_base":"https://cyberark.test","cyberark_api_key":"{}"}}"#,
        sealed(cipher.as_ref(), "cyberark-key")
    );
    harness.database().seed_override("cyberark", &config).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_cyberark_config().await;
    let guard = reloads.reloader.lock().await;
    let settings = guard.environment.snapshot();
    assert_eq!(
        settings.values.get("CYBERARK_API_BASE").map(String::as_str),
        Some("https://cyberark.test")
    );
    assert_eq!(
        settings.values.get("CYBERARK_API_KEY").map(String::as_str),
        Some("cyberark-key")
    );
    assert_eq!(
        guard.control.active_manager(),
        Some(KeyManagementSystem::Cyberark)
    );
    assert!(guard.state.cyberark_last_config.is_some());
    assert_eq!(
        installed_system(&lookup),
        Some(KeyManagementSystem::Cyberark)
    );
    drop(guard);
    harness.database().seed_override("cyberark", "null").await;
    reloads.reload_cyberark_config().await;
    let cleared = reloads.reloader.lock().await;
    assert_eq!(cleared.control.active_manager(), None);
    assert!(cleared.state.cyberark_last_config.is_none());
    assert_eq!(installed_system(&lookup), None);
    drop(cleared);
    harness.close().await;
}

fn installed_system(lookup: &SecretLookup) -> Option<KeyManagementSystem> {
    lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_deref()
        .and_then(|manager| manager.system)
}

#[tokio::test]
async fn stored_cache_settings_row_reaches_the_cache_runtime() {
    let harness = Harness::start(None).await;
    let cipher = cipher();
    let row = format!(
        r#"{{"type":"redis","host":"cache.test","password":"{}","redis_type":"node"}}"#,
        sealed(cipher.as_ref(), "cache-secret")
    );
    harness.database().seed_cache(&row).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_cache_settings().await;
    assert_eq!(
        harness.cache_reinit.calls(),
        vec![
            "init_cache".to_owned(),
            "switch_on_response_caching".to_owned()
        ]
    );
    let params = &harness.cache_reinit.params()[0];
    assert_eq!(
        params.get("host"),
        Some(&Json::Text("cache.test".to_owned()))
    );
    assert_eq!(
        params.get("password"),
        Some(&Json::Text("cache-secret".to_owned()))
    );
    assert_eq!(params.get("redis_type"), None);
    let stored = harness
        .cache_settings
        .last_params()
        .expect("the params were stored");
    assert_eq!(
        stored.get("host"),
        Some(&Json::Text("cache.test".to_owned()))
    );
    harness.close().await;
}

#[tokio::test]
async fn an_unchanged_cache_settings_row_skips_reinit() {
    let harness = Harness::start(None).await;
    harness
        .database()
        .seed_cache(r#"{"type":"redis","host":"cache.test"}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_cache_settings().await;
    reloads.reload_cache_settings().await;
    assert_eq!(
        harness.cache_reinit.calls(),
        vec![
            "init_cache".to_owned(),
            "switch_on_response_caching".to_owned()
        ]
    );
    harness.close().await;
}

#[tokio::test]
async fn a_changed_cache_settings_row_reinits_the_cache_runtime() {
    let harness = Harness::start(None).await;
    harness
        .database()
        .seed_cache(r#"{"type":"redis","host":"cache.test"}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_cache_settings().await;
    harness
        .database()
        .seed_cache(r#"{"type":"redis","host":"other.test"}"#)
        .await;
    reloads.reload_cache_settings().await;
    assert_eq!(harness.cache_reinit.params().len(), 2);
    assert_eq!(
        harness.cache_reinit.params()[1].get("host"),
        Some(&Json::Text("other.test".to_owned()))
    );
    harness.close().await;
}

#[tokio::test]
async fn an_unregistered_websearch_row_leaves_callbacks_empty() {
    let harness = Harness::start(None).await;
    let (logs, _guard) = capture_logs();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_websearch_interception().await;
    assert!(
        callbacks::callbacks(harness.logging.as_ref())
            .await
            .is_empty()
    );
    assert!(logs.contents().is_empty());
    harness.close().await;
}

#[tokio::test]
async fn stored_websearch_row_registers_the_callback() {
    let harness = Harness::start(None).await;
    let (logs, _guard) = capture_logs();
    harness
        .database()
        .seed_litellm(
            r#"{"websearch_interception_params":{"enabled":true,"search_tool_name":"web-search"}}"#,
        )
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_websearch_interception().await;
    let listed = callbacks::callbacks(harness.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].class_name(), "WebSearchInterceptionLogger");
    let applied = reloads
        .websearch
        .logger
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("the callback received its params");
    assert_eq!(applied.enabled_providers, Some(vec!["bedrock".to_owned()]));
    assert_eq!(applied.search_tool_name.as_deref(), Some("web-search"));
    let guard = reloads.reloader.lock().await;
    assert_eq!(
        guard.last_websearch,
        Some(json(r#"{"enabled":true,"search_tool_name":"web-search"}"#))
    );
    drop(guard);
    assert!(
        logs.contents()
            .contains("Web search interception reinitialized from DB")
    );
    harness.close().await;
}

#[tokio::test]
async fn disabled_websearch_row_unregisters_the_callback() {
    let harness = Harness::start(None).await;
    let (logs, _guard) = capture_logs();
    harness
        .database()
        .seed_litellm(r#"{"websearch_interception_params":{"enabled":true}}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_websearch_interception().await;
    assert_eq!(
        callbacks::callbacks(harness.logging.as_ref()).await.len(),
        1
    );
    harness
        .database()
        .seed_litellm(r#"{"websearch_interception_params":{"enabled":false}}"#)
        .await;
    let cache = reloads.config_view();
    cache.evict("litellm_settings").await.unwrap();
    reloads.reload_websearch_interception().await;
    assert!(
        callbacks::callbacks(harness.logging.as_ref())
            .await
            .is_empty()
    );
    assert!(logs.contents().contains("Web search interception disabled"));
    harness.close().await;
}

#[tokio::test]
async fn stored_semantic_filter_row_rebuilds_the_hook_with_the_router() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    let (logs, _guard) = capture_logs();
    harness
        .database()
        .seed_litellm(
            r#"{"mcp_semantic_tool_filter":{"enabled":true,"embedding_model":"text-embedding-3-large","top_k":5,"similarity_threshold":0.5}}"#,
        )
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    assert!(!reloads.semantic_filter.is_ready().await);
    reloads.reload_semantic_filter().await;
    assert!(reloads.semantic_filter.is_ready().await);
    let built = runtime.settings();
    assert_eq!(built.len(), 1);
    assert!(built[0].enabled);
    assert_eq!(built[0].embedding_model, "text-embedding-3-large");
    assert_eq!(built[0].top_k, 5_usize);
    assert_eq!(built[0].similarity_threshold.to_bits(), 0.5_f64.to_bits());
    assert!(
        logs.contents()
            .contains("MCP Semantic Filter reinitialized from DB")
    );
    reloads.reload_semantic_filter().await;
    assert_eq!(runtime.builds(), 1);
    harness
        .database()
        .seed_litellm(r#"{"mcp_semantic_tool_filter":{"enabled":false}}"#)
        .await;
    let cache = reloads.config_view();
    cache.evict("litellm_settings").await.unwrap();
    reloads.reload_semantic_filter().await;
    assert!(!reloads.semantic_filter.is_ready().await);
    assert_eq!(runtime.builds(), 1);
    assert!(logs.contents().contains("MCP Semantic Filter disabled"));
    harness.close().await;
}

#[tokio::test]
async fn a_stored_row_rebuilds_the_hook_in_the_slot_the_lifespan_installed() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    let slot = Arc::new(SemanticFilterSlot::default());
    install_semantic_filter(&harness.logging, Arc::clone(&slot)).unwrap();
    harness
        .database()
        .seed_litellm(
            r#"{"mcp_semantic_tool_filter":{"enabled":true,"embedding_model":"embed-db"}}"#,
        )
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_semantic_filter().await;
    let hook = slot.current().unwrap();
    assert_eq!(hook.settings.embedding_model, "embed-db");
    assert!(!reloads.semantic_filter.is_ready().await);
    harness
        .database()
        .seed_litellm(r#"{"mcp_semantic_tool_filter":{"enabled":false}}"#)
        .await;
    reloads
        .config_view()
        .evict("litellm_settings")
        .await
        .unwrap();
    reloads.reload_semantic_filter().await;
    assert!(slot.current().is_none());
    assert_eq!(runtime.builds(), 1);
    harness.close().await;
}

#[tokio::test]
async fn an_enabled_semantic_filter_without_a_router_stays_unready() {
    let harness = Harness::start(None).await;
    let (logs, _guard) = capture_logs();
    harness
        .database()
        .seed_litellm(r#"{"mcp_semantic_tool_filter":{"enabled":true}}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_semantic_filter().await;
    assert!(!reloads.semantic_filter.is_ready().await);
    assert!(
        logs.contents()
            .contains("Cannot initialize semantic filter: llm_router is None")
    );
    reloads.reload_semantic_filter().await;
    assert!(logs.contents().contains(
        "Semantic filter settings unchanged, but hook is missing or uninitialized. Reinitializing."
    ));
    harness.close().await;
}

#[tokio::test]
async fn concurrent_semantic_reloads_rebuild_once() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    harness
        .database()
        .seed_litellm(r#"{"mcp_semantic_tool_filter":{"enabled":true}}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let _results = tokio::join!(
        reloads.reload_semantic_filter(),
        reloads.reload_semantic_filter()
    );
    assert_eq!(runtime.builds(), 1);
    assert_eq!(runtime.max_active(), 1);
    assert!(reloads.semantic_filter.is_ready().await);
    harness.close().await;
}

#[tokio::test]
async fn every_reload_logs_a_database_failure_instead_of_raising() {
    let harness = Harness::unconnected(None);
    let (logs, _guard) = capture_logs();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_beta_headers().await;
    reloads.reload_sso_settings().await;
    reloads.reload_cache_settings().await;
    reloads.reload_semantic_filter().await;
    reloads.reload_websearch_interception().await;
    reloads.reload_vault_config().await;
    reloads.reload_cyberark_config().await;
    let text = logs.contents();
    assert!(text.contains("Error in _check_and_reload_anthropic_beta_headers:"));
    assert!(text.contains("ProxyConfig:_init_sso_settings_in_db - "));
    assert!(text.contains("CacheSettingsManager::init_cache_settings_in_db - "));
    assert!(text.contains("Error initializing semantic filter settings from DB:"));
    assert!(text.contains("Error initializing web search interception settings from DB:"));
    assert!(text.contains("Error loading Hashicorp Vault config override from DB:"));
    assert!(text.contains("Error loading CyberArk config override from DB:"));
}

#[tokio::test]
async fn both_search_loaders_use_prefetched_settings() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    harness.database().seed_litellm(
        r#"{"websearch_interception_params":{"enabled":true},"mcp_semantic_tool_filter":{"enabled":true}}"#,
    ).await;
    prefetch_settings(&reloads).await;
    harness.database().seed_litellm("{}").await;
    reloads.reload_websearch_interception().await;
    reloads.reload_semantic_filter().await;
    assert_eq!(runtime.builds(), 1);
    assert_eq!(
        callbacks::callbacks(harness.logging.as_ref()).await.len(),
        2
    );
    harness.close().await;
}

#[tokio::test]
async fn both_search_loaders_respect_a_prefetched_miss() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    prefetch_settings(&reloads).await;
    harness.database().seed_litellm(
        r#"{"websearch_interception_params":{"enabled":true},"mcp_semantic_tool_filter":{"enabled":true}}"#,
    ).await;
    reloads.reload_semantic_filter().await;
    reloads.reload_websearch_interception().await;
    assert_eq!(runtime.builds(), 0);
    assert!(
        callbacks::callbacks(harness.logging.as_ref())
            .await
            .is_empty()
    );
    harness.close().await;
}

async fn prefetch_settings(reloads: &DatabaseSettingsReloads<LocalMemoryOps>) {
    let client = config_client(&reloads.handle);
    let operations = reloads
        .ports
        .operations(&client, reloads.ports.failures.as_ref());
    let store = TableConfigParamStore {
        operations: &operations,
    };
    reloads
        .config_view()
        .prefetch(&store, &["litellm_settings".to_owned()])
        .await;
}

#[tokio::test]
async fn stalled_override_read_releases_the_reloader() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let mut reloads = harness.reloads(&dual);
    let (logs, _guard) = capture_logs();
    let mut session = harness.database().handle.store.session().await.unwrap();
    let transaction = session.transaction().await.unwrap();
    transaction
        .batch_execute(r#"LOCK TABLE "LiteLLM_ConfigOverrides" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let reader = harness.database().single_connection_store();
    reloads.handle.store = Arc::clone(&reader);
    reloads.ports.settings.query_timeout = Duration::from_millis(100);
    timeout(Duration::from_secs(2), reloads.reload_vault_config())
        .await
        .unwrap();
    assert!(logs.contents().contains("config override read timed out"));
    drop(reloads.reloader.try_lock().unwrap());
    timeout(Duration::from_secs(2), async {
        let other = reader.session().await.unwrap();
        other.simple_query("SELECT 1").await.unwrap();
    })
    .await
    .unwrap();
    reader.pool.as_ref().unwrap().close();
    transaction.rollback().await.unwrap();
    drop(session);
    harness.close().await;
}

#[tokio::test]
async fn null_cyberark_restores_deployment_credentials() {
    let harness = Harness::start(None).await;
    let mut deployment = harness.environment.lock().await;
    deployment.insert(
        "CYBERARK_API_BASE".to_owned(),
        "https://boot.test".to_owned(),
    );
    deployment.insert("CYBERARK_API_KEY".to_owned(), "boot-key".to_owned());
    drop(deployment);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let config = format!(
        r#"{{"cyberark_api_base":"https://override.test","cyberark_api_key":"{}"}}"#,
        sealed(harness.cipher.as_ref(), "override-key")
    );
    harness.database().seed_override("cyberark", &config).await;
    reloads.reload_cyberark_config().await;
    let applied = harness.environment.lock().await;
    assert_eq!(
        applied.get("CYBERARK_API_KEY").map(String::as_str),
        Some("override-key")
    );
    drop(applied);
    harness.database().seed_override("cyberark", "null").await;
    reloads.reload_cyberark_config().await;
    let restored = harness.environment.lock().await;
    assert_eq!(
        restored.get("CYBERARK_API_BASE").map(String::as_str),
        Some("https://boot.test")
    );
    assert_eq!(
        restored.get("CYBERARK_API_KEY").map(String::as_str),
        Some("boot-key")
    );
    drop(restored);
    assert_eq!(
        reloads.reloader.lock().await.control.active_manager(),
        Some(KeyManagementSystem::Cyberark)
    );
    harness.close().await;
}

#[tokio::test]
async fn vault_read_retries_once_after_a_transport_failure() {
    let harness = Harness::start(None).await;
    let database = harness.database();
    let config = format!(
        r#"{{"vault_addr":"https://vault.test","vault_token":"{}"}}"#,
        sealed(harness.cipher.as_ref(), "retry-token")
    );
    database.seed_override("hashicorp_vault", &config).await;
    let session = database.handle.store.session().await.unwrap();
    session.batch_execute(FAIL_FIRST_READ).await.unwrap();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (logs, _guard) = capture_logs();
    reloads.reload_vault_config().await;
    assert!(logs.contents().contains("attempting reconnect-and-retry"));
    let attempts = session
        .query_one("SELECT last_value FROM read_attempts", &[])
        .await
        .unwrap();
    assert_eq!(attempts.try_get::<_, i64>(0).unwrap(), 2);
    let live = harness.environment.lock().await;
    assert_eq!(
        live.get("HCP_VAULT_TOKEN").map(String::as_str),
        Some("retry-token")
    );
    drop(live);
    drop(session);
    harness.close().await;
}

const FAIL_FIRST_READ: &str = r#"
CREATE SEQUENCE read_attempts;
CREATE FUNCTION read_override(value jsonb) RETURNS jsonb AS $$
BEGIN
    IF nextval('read_attempts') = 1 THEN
        RAISE EXCEPTION 'transient database connection failure' USING ERRCODE = '08006';
    END IF;
    RETURN value;
END;
$$ LANGUAGE plpgsql;
ALTER TABLE "LiteLLM_ConfigOverrides" RENAME TO original_overrides;
CREATE VIEW "LiteLLM_ConfigOverrides" AS
    SELECT config_type, read_override(config_value) AS config_value FROM original_overrides;
"#;

#[tokio::test]
async fn failed_beta_write_is_not_retried_and_keeps_force_reload() {
    let harness = Harness::start(None).await;
    let database = harness.database();
    let forced = r#"{"force_reload":true}"#;
    database.seed_setting(BETA_HEADERS_PARAM, forced).await;
    let session = database.handle.store.session().await.unwrap();
    session.batch_execute(FAIL_FIRST_BETA_WRITE).await.unwrap();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (logs, _guard) = capture_logs();
    reloads.reload_beta_headers().await;
    assert_eq!(harness.beta.calls(), 1);
    assert_eq!(
        harness.periodic_reloads.last_beta_headers_reload(),
        Some(moment(1))
    );
    let attempts = session
        .query_one("SELECT last_value FROM beta_write_attempts", &[])
        .await
        .unwrap();
    assert_eq!(attempts.try_get::<_, i64>(0).unwrap(), 1);
    let text = logs.contents();
    assert!(text.contains("Error in _check_and_reload_anthropic_beta_headers"));
    assert!(text.contains("the beta-header reload request could not be cleared"));
    assert_eq!(beta_config(database).await, Some(json_data(forced)));
    drop(session);
    harness.close().await;
}

const FAIL_FIRST_BETA_WRITE: &str = r#"
CREATE SEQUENCE beta_write_attempts;
CREATE FUNCTION fail_beta_update() RETURNS trigger AS $$
BEGIN
    IF nextval('beta_write_attempts') = 1 THEN
        RAISE EXCEPTION 'transient beta config write failure' USING ERRCODE = '08006';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER fail_beta_update BEFORE UPDATE ON "LiteLLM_Config"
    FOR EACH ROW
    WHEN (OLD."param_name" = 'anthropic_beta_headers_reload_config')
    EXECUTE FUNCTION fail_beta_update();
"#;

#[tokio::test]
async fn server_statement_timeout_maps_canceled_and_other_errors() {
    let harness = Harness::start(None).await;
    let session = harness.database().handle.store.session().await.unwrap();
    session
        .batch_execute("SET statement_timeout = '1ms'")
        .await
        .unwrap();
    let canceled = statement(
        "query",
        Duration::from_secs(2),
        session.query("SELECT pg_sleep(1)", &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(canceled, TableOpsError::Timeout { .. }));
    session
        .batch_execute("SET statement_timeout = 0")
        .await
        .unwrap();
    let ordinary = statement(
        "query",
        Duration::from_secs(2),
        session.query("SELECT unknown_column", &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(ordinary, TableOpsError::Database { .. }));
    drop(session);
    harness.close().await;
}

async fn beta_lock_wait_ends(store: &PostgresStore) -> bool {
    let observer = store.session().await.unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let waiting: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid WHERE NOT l.granted AND a.datname = current_database()",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting == 0 {
                return true;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or(false)
}

#[tokio::test]
async fn locked_beta_update_times_out_and_keeps_force_reload() {
    let harness = Harness::start(None).await;
    let database = harness.database();
    let forced = r#"{"force_reload":true}"#;
    database.seed_setting(BETA_HEADERS_PARAM, forced).await;
    let mut session = database.handle.store.session().await.unwrap();
    let transaction = session.transaction().await.unwrap();
    transaction
        .query_one(
            r#"SELECT param_name FROM "LiteLLM_Config" WHERE param_name = $1 FOR UPDATE"#,
            &[&BETA_HEADERS_PARAM],
        )
        .await
        .unwrap();
    let dual = dual_cache();
    let mut reloads = harness.reloads(&dual);
    reloads.ports.settings.query_timeout = Duration::from_millis(100);
    let (logs, _guard) = capture_logs();
    timeout(Duration::from_secs(3), reloads.reload_beta_headers())
        .await
        .unwrap();
    assert_eq!(harness.beta.calls(), 1);
    let text = logs.contents();
    assert!(text.contains("Error in _check_and_reload_anthropic_beta_headers"));
    assert!(text.contains("did not finish within"));
    assert!(
        beta_lock_wait_ends(&database.handle.store).await,
        "the blocked beta update still waited for the row lock"
    );
    drop(reloads.reloader.try_lock().unwrap());
    transaction.rollback().await.unwrap();
    drop(session);
    assert_eq!(beta_config(database).await, Some(json_data(forced)));
    harness.close().await;
}

#[tokio::test]
async fn stalled_sso_and_cache_reads_release_the_reloader() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let mut reloads = harness.reloads(&dual);
    let (logs, _guard) = capture_logs();
    let mut session = harness.database().handle.store.session().await.unwrap();
    let transaction = session.transaction().await.unwrap();
    transaction
        .batch_execute(
            r#"LOCK TABLE "LiteLLM_SSOConfig", "LiteLLM_CacheConfig" IN ACCESS EXCLUSIVE MODE"#,
        )
        .await
        .unwrap();
    reloads.read_timeout = Duration::from_millis(100);
    timeout(Duration::from_secs(3), async {
        reloads.reload_sso_settings().await;
        reloads.reload_cache_settings().await;
    })
    .await
    .unwrap();
    assert!(logs.contents().contains("SSO settings read timed out"));
    assert!(logs.contents().contains("cache settings read timed out"));
    drop(reloads.reloader.try_lock().unwrap());
    transaction.rollback().await.unwrap();
    drop(session);
    harness.close().await;
}

#[tokio::test]
async fn bounded_beta_rows_preserve_schedule_operations() {
    let harness = Harness::start(None).await;
    harness
        .database()
        .seed_setting(RELOAD_CONFIG_PARAM_NAME, r#"{"interval_hours":6}"#)
        .await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let client = config_client(&reloads.handle);
    let operations = reloads
        .ports
        .operations(&client, reloads.ports.failures.as_ref());
    let cache = &reloads.config_view();
    let rows = BoundedBetaRows {
        rows: DatabaseReloadConfigRows {
            client: Some(reloads.handle.client()),
            evictor: &CacheEvictor { cache },
            cache,
            deadlines: ScheduleDeadlines::default(),
            store: &TableConfigParamStore {
                operations: &operations,
            },
        },
        store: Arc::clone(&reloads.handle.store),
        settings: reloads.ports.settings,
    };
    rows.record_run(moment(4)).await.unwrap();
    let schedule = rows.read_schedule().await.unwrap().unwrap();
    assert_eq!(schedule.interval_hours, Some(6));
    assert_eq!(schedule.last_run_at, Some(moment(4)));
    harness.close().await;
}

#[tokio::test]
async fn vault_retry_reports_the_second_read_failure() {
    let harness = Harness::start(None).await;
    let database = harness.database();
    database.seed_override("hashicorp_vault", "{}").await;
    let session = database.handle.store.session().await.unwrap();
    let fail_again = FAIL_FIRST_READ.replace(
        "RETURN value;",
        "RAISE EXCEPTION 'invalid data' USING ERRCODE = '22000';",
    );
    session.batch_execute(&fail_again).await.unwrap();
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (logs, _guard) = capture_logs();
    reloads.reload_vault_config().await;
    let text = logs.contents();
    assert!(text.contains("attempting reconnect-and-retry"));
    assert!(text.contains("config override read failed: the database operation failed"));
    assert!(
        reloads
            .reloader
            .lock()
            .await
            .state
            .vault_last_config
            .is_none()
    );
    drop(session);
    harness.close().await;
}

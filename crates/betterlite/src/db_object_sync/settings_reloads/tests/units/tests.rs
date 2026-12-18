#![cfg(test)]

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_core::api::messages_native_execute::seams::PreRequestHook as _;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_db::reload_schedule::evictor::ConfigParamEvictor as _;
use betterlite_db::table_ops::{OperationCallType, TableFailureEvent, TableOpsError};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server::proxy_logging::state::callbacks;
use betterlite_server::proxy_logging::testing::proxy_logging as test_proxy_logging;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    HeaderHooks, HeadersContext, HookOverrides, PostCallHooks, PreCallReturn, RequestHooks,
    StreamingHooks,
};
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_ops::config_param_cache::{CONFIG_CACHE_PREFIX, ConfigParamCache};
use betterlite_server_ops::db_settings_reload::SettingsReloadError;
use betterlite_server_ops::db_settings_reload::ports::{
    SecretManagerSelection as _, SemanticFilterConfig, SemanticFilterReload as _,
    SettingsRows as _, WebsearchInterception as _,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use rstest::rstest;

use super::support::{FakeRuntime, Harness, dual_cache};
use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::settings_reloads::evictor::CacheEvictor;
use crate::db_object_sync::settings_reloads::rows::availability_snapshot;
use crate::db_object_sync::settings_reloads::secret_manager::{
    SelectingSecretManager, system_name,
};
use crate::db_object_sync::settings_reloads::semantic_filter::SemanticFilterSlotReload;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;

#[tokio::test]
async fn retains_the_deployment_cipher_and_warning_memory() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let reloader = reloads.reloader.lock().await;
    assert!(Arc::ptr_eq(&harness.cipher, &reloader.cipher));
    assert!(Arc::ptr_eq(&harness.warnings, &reloader.warnings));
    let warnings = Arc::clone(&reloader.warnings);
    drop(reloader);
    assert!(harness.warnings.first_stdio_flag());
    assert!(!warnings.first_stdio_flag());
}

#[tokio::test]
async fn table_ports_use_the_noop_retry_helpers() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let table = reloads.ports.table_ports(reloads.ports.failures.as_ref());
    assert_eq!(table.jitter.uniform_nanos(500), 0);
    let error: TableOpsError<Infallible> = TableOpsError::NoDbConnected;
    let event = TableFailureEvent {
        call_type: OperationCallType::GetData,
        error: &error,
        traceback: String::new(),
        duration: Duration::ZERO,
    };
    table.sink.record(event).await;
    table.invalidator.invalidate_param("param").await;
}

#[test]
fn availability_snapshot_copies_both_flags() {
    let original = Availability::default();
    original.reader_unavailable.store(true, Ordering::SeqCst);
    let snapshot = availability_snapshot(&original);
    snapshot.writer_unavailable.store(true, Ordering::SeqCst);
    assert!(snapshot.reader_unavailable.load(Ordering::SeqCst));
    assert!(snapshot.writer_unavailable.load(Ordering::SeqCst));
    assert!(!original.writer_unavailable.load(Ordering::SeqCst));
    original.reader_unavailable.store(false, Ordering::SeqCst);
    assert!(snapshot.reader_unavailable.load(Ordering::SeqCst));
}

#[rstest]
#[case::aws_kms(KeyManagementSystem::AwsKms, "aws_kms")]
#[case::aws_secret_manager(KeyManagementSystem::AwsSecretManager, "aws_secret_manager")]
#[case::google_secret_manager(KeyManagementSystem::GoogleSecretManager, "google_secret_manager")]
#[case::google_kms(KeyManagementSystem::GoogleKms, "google_kms")]
#[case::hashicorp_vault(KeyManagementSystem::HashicorpVault, "hashicorp_vault")]
#[case::cyberark(KeyManagementSystem::Cyberark, "cyberark")]
#[case::azure_key_vault(KeyManagementSystem::AzureKeyVault, "azure_key_vault")]
#[case::local(KeyManagementSystem::Local, "local")]
#[case::custom(KeyManagementSystem::Custom, "custom")]
fn system_name_maps_every_key_management_system(
    #[case] system: KeyManagementSystem,
    #[case] expected: &str,
) {
    assert_eq!(system_name(system), expected);
}

#[test]
fn selecting_secret_manager_tracks_and_drops_the_active_manager() {
    let lookup = SecretLookup::environment_only();
    let mut selection = SelectingSecretManager {
        manager: Arc::clone(&lookup.manager),
        settings: Settings::default(),
        ssl_verify: None,
    };
    assert_eq!(selection.active_manager(), None);
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned())]),
    };
    selection
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect("vault credentials select a manager");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    check_rejected_selection(&mut selection, &vault);
    selection.drop_active_manager();
    assert_eq!(selection.active_manager(), None);
}

#[test]
fn selection_installs_and_drops_through_the_lookup_cell() {
    let lookup = SecretLookup::environment_only();
    let mirror = lookup.clone();
    let mut selection = SelectingSecretManager {
        manager: Arc::clone(&lookup.manager),
        settings: Settings::default(),
        ssl_verify: None,
    };
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([
            (
                "HCP_VAULT_ADDR".to_owned(),
                "http://vault.test:8200".to_owned(),
            ),
            ("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned()),
        ]),
    };
    selection
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect("vault credentials select a manager");
    let installed = mirror
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = installed
        .as_ref()
        .expect("the clone sees the installed manager");
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    selection.drop_active_manager();
    let dropped = mirror
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(dropped.is_none());
    assert_eq!(selection.active_manager(), None);
}

fn check_rejected_selection(selection: &mut SelectingSecretManager, vault: &EnvironmentSnapshot) {
    let local = selection
        .initialize(KeyManagementSystem::Local, vault)
        .expect_err("local has no manager");
    assert_eq!(local.message, "Invalid Key Management System selected");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    let refused = selection
        .initialize(
            KeyManagementSystem::HashicorpVault,
            &EnvironmentSnapshot::default(),
        )
        .expect_err("vault needs a credential");
    assert_eq!(
        refused.message,
        "initializing the Vault secret manager failed"
    );
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
}

#[tokio::test]
async fn cache_evictor_deletes_the_prefixed_key() {
    let dual = dual_cache();
    let key = format!("{CONFIG_CACHE_PREFIX}some_param");
    let cache = ConfigParamCache {
        cache: &dual,
        ttl_seconds: 60.0_f64,
    };
    let evictor = CacheEvictor { cache: &cache };
    dual.async_set_cache(
        &key,
        &Json::Text("cached".to_owned()),
        CacheOptions {
            ttl: Some(60.0_f64),
            local_only: false,
            refresh_ttl: false,
        },
    )
    .await;
    assert!(dual.async_get_cache(&key, false).await.is_some());
    evictor
        .evict_param("some_param")
        .await
        .expect("the key evicts");
    assert!(dual.async_get_cache(&key, false).await.is_none());
}

#[tokio::test]
async fn semantic_filter_slot_builds_with_the_resolved_config() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: Some("embed".to_owned()),
        top_k: Some(7_i64),
        similarity_threshold: Some(0.8_f64),
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    assert!(slot.is_ready().await);
    let built = runtime.settings();
    assert_eq!(built.len(), 1);
    assert!(built[0].enabled);
    assert_eq!(built[0].embedding_model, "embed");
    assert_eq!(built[0].top_k, 7_usize);
    assert_eq!(built[0].similarity_threshold.to_bits(), 0.8_f64.to_bits());
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].class_name(), "SemanticToolFilterHook");
}

#[tokio::test]
async fn semantic_filter_callback_has_lifecycle_overrides() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks {
                response_headers: true,
                accepts_call_info: false,
            },
            streaming: StreamingHooks::default(),
        }
    );
    assert!(!listed[0].is_base_logger());
    assert!(!listed[0].enforces_request_content());
    assert!(!listed[0].use_native_lifecycle_hooks());
    assert!(listed[0].guardrail().is_none());
}

#[tokio::test]
async fn semantic_filter_callback_passes_requests() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let mut request = RequestObject::new();
    assert_eq!(
        listed[0]
            .pre_call(
                &principal,
                &mut request,
                HookCallType::Known(CallType::Completion),
            )
            .await
            .expect("requests without tools pass through"),
        PreCallReturn::Unchanged
    );
}

#[tokio::test]
async fn semantic_filter_callback_skips_unlisted_call_types_before_filtering() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let request_text = r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy"}],"messages":[{"role":"user","content":"weather"}]}"#;
    let mut request: RequestObject = serde_json::from_str(request_text).unwrap();
    let before = request.clone();
    assert_eq!(
        listed[0]
            .pre_call(
                &principal,
                &mut request,
                HookCallType::Unlisted("alist_skills"),
            )
            .await
            .expect("an unlisted call type skips the filter"),
        PreCallReturn::Unchanged
    );
    assert_eq!(request, before);
}

#[tokio::test]
async fn semantic_filter_callback_filters_listed_call_types() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let request_text = r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy"}],"messages":[{"role":"user","content":"weather"}]}"#;
    let mut request: RequestObject = serde_json::from_str(request_text).unwrap();
    let before = request.clone();
    assert_eq!(
        listed[0]
            .pre_call(
                &principal,
                &mut request,
                HookCallType::Known(CallType::Completion),
            )
            .await
            .expect("a listed call type runs the filter"),
        PreCallReturn::Unchanged
    );
    assert_ne!(request, before);
}

#[tokio::test]
async fn semantic_filter_callback_sets_response_header() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let mut metadata = RequestObject::new();
    metadata.insert(
        "litellm_semantic_filter_stats".to_owned(),
        JsonValue::String("3->2".to_owned()),
    );
    let mut request_with_metadata = RequestObject::new();
    request_with_metadata.insert("metadata".to_owned(), JsonValue::Object(metadata));
    let headers = listed[0]
        .response_headers(
            &request_with_metadata,
            &principal,
            &JsonValue::Null,
            &HeadersContext::default(),
        )
        .await
        .expect("semantic filter headers are returned");
    assert_eq!(
        headers.get("x-litellm-semantic-filter").map(String::as_str),
        Some("3->2")
    );
}

#[tokio::test]
async fn semantic_filter_slot_clears_and_refuses_without_enabled_or_router() {
    let (logs, _guard) = capture_logs();
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let mut config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    assert_eq!(callbacks::callbacks(proxy.logging.as_ref()).await.len(), 1);
    assert!(!slot.rebuild(&config, None).await);
    assert!(!slot.is_ready().await);
    assert!(
        callbacks::callbacks(proxy.logging.as_ref())
            .await
            .is_empty()
    );
    config.enabled = false;
    assert!(!slot.rebuild(&config, Some(&router)).await);
    assert!(!slot.is_ready().await);
    assert_eq!(runtime.builds(), 1);
    assert!(
        logs.contents()
            .contains("Cannot initialize semantic filter: llm_router is None")
    );
}

#[tokio::test]
async fn semantic_filter_slot_reports_a_failed_build() {
    let (logs, _guard) = capture_logs();
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(true));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(!slot.rebuild(&config, Some(&router)).await);
    assert!(!slot.is_ready().await);
    assert!(
        callbacks::callbacks(proxy.logging.as_ref())
            .await
            .is_empty()
    );
    assert_eq!(runtime.builds(), 1);
    assert!(
        logs.contents()
            .contains("Failed to initialize MCP semantic tool filter:")
    );
}

#[tokio::test]
async fn websearch_callbacks_install_a_request_hook() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let logging = proxy.logging;
    let websearch = WebsearchCallbacks::new(logging.as_ref());
    assert!(!websearch.is_registered());
    assert!(callbacks::callbacks(logging.as_ref()).await.is_empty());
    let params = WebsearchParams {
        enabled_providers: vec!["bedrock".to_owned()],
        search_tool_name: Some("search".to_owned()),
        max_agentic_loops: None,
    };
    websearch.apply(Some(&params));
    assert!(websearch.is_registered());
    assert_eq!(websearch.callback_name(), "WebSearchInterceptionLogger");
    let listed = callbacks::callbacks(logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    let entry = &listed[0];
    assert_eq!(entry.class_name(), "WebSearchInterceptionLogger");
    assert!(entry.overrides().request.pre_call);
    assert!(!entry.is_base_logger());
    assert!(!entry.enforces_request_content());
    assert!(!entry.use_native_lifecycle_hooks());
    assert!(entry.guardrail().is_none());
    websearch.apply(None);
    assert!(!websearch.is_registered());
    assert!(callbacks::callbacks(logging.as_ref()).await.is_empty());
}

#[tokio::test]
async fn websearch_callback_skips_anthropic_messages() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let logging = proxy.logging;
    let websearch = WebsearchCallbacks::new(logging.as_ref());
    let params = WebsearchParams {
        enabled_providers: vec!["bedrock".to_owned()],
        search_tool_name: None,
        max_agentic_loops: None,
    };
    websearch.apply(Some(&params));
    let listed = callbacks::callbacks(logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let mut request: RequestObject = serde_json::from_str(
        r#"{"model":"bedrock/anthropic.claude-v2","tools":[{"type":"web_search_20250305","name":"web_search"}],"stream":true}"#,
    )
    .unwrap();
    let before = request.clone();
    let outcome = listed[0]
        .pre_call(
            &principal,
            &mut request,
            HookCallType::Known(CallType::AnthropicMessages),
        )
        .await
        .expect("anthropic messages skip the rewrite");
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(request, before);
}

#[tokio::test]
async fn websearch_callback_rewrites_unlisted_call_types() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let logging = proxy.logging;
    let websearch = WebsearchCallbacks::new(logging.as_ref());
    let params = WebsearchParams {
        enabled_providers: vec!["bedrock".to_owned()],
        search_tool_name: None,
        max_agentic_loops: None,
    };
    websearch.apply(Some(&params));
    let listed = callbacks::callbacks(logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let mut request: RequestObject = serde_json::from_str(
        r#"{"model":"bedrock/anthropic.claude-v2","tools":[{"type":"web_search_20250305","name":"web_search"}],"stream":true}"#,
    )
    .unwrap();
    let outcome = listed[0]
        .pre_call(
            &principal,
            &mut request,
            HookCallType::Unlisted("alist_skills"),
        )
        .await
        .expect("an unlisted call type reaches the logger as no call type");
    let PreCallReturn::Data(changed) = outcome else {
        panic!("the unlisted call type skipped the rewrite");
    };
    assert_eq!(changed.get("stream"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        changed.get("_websearch_interception_emit_native_blocks"),
        Some(&JsonValue::Bool(true))
    );
}

#[tokio::test]
async fn read_failures_retain_the_cache_and_override_sources() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let cache = SettingsReloadError::from(reloads.litellm_settings().await.unwrap_err());
    assert!(cache.source().unwrap().is::<ConfigParamCacheError>());
    let failed = reloads
        .config_override(OverrideKind::CyberArk)
        .await
        .unwrap_err();
    assert_eq!(failed.database.error_type, ErrorType::Other);
    let error = SettingsReloadError::from(failed);
    assert!(error.source().unwrap().is::<TableOpsError<Infallible>>());
}

#[tokio::test]
async fn override_read_classifies_pool_failures_without_losing_the_source() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    harness
        .database()
        .handle
        .store
        .pool
        .as_ref()
        .unwrap()
        .close();
    let cache = reloads.litellm_settings().await.unwrap_err();
    assert_eq!(cache.database.error_type, ErrorType::Connect);
    assert!(matches!(
        cache.source.database_source(),
        Some(NativeDbError::Pool { .. })
    ));
    let failed = reloads
        .config_override(OverrideKind::HashicorpVault)
        .await
        .unwrap_err();
    assert_eq!(failed.database.error_type, ErrorType::Connect);
    let source = failed
        .source()
        .unwrap()
        .downcast_ref::<TableOpsError<Infallible>>()
        .unwrap();
    assert!(matches!(
        source.database_source(),
        Some(NativeDbError::Pool { .. })
    ));
    harness.close().await;
}

#[tokio::test]
async fn malformed_cached_settings_preserve_the_decoder_error() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let key = format!("{CONFIG_CACHE_PREFIX}litellm_settings");
    let incomplete: Json = serde_json::from_str("{}").unwrap();
    dual.async_set_cache(
        &key,
        &incomplete,
        CacheOptions {
            ttl: Some(60.0_f64),
            local_only: false,
            refresh_ttl: false,
        },
    )
    .await;
    let reloads = harness.reloads(&dual);
    let failed = reloads.litellm_settings().await.unwrap_err();
    assert_eq!(failed.database.error_type, ErrorType::Other);
    let error = SettingsReloadError::from(failed);
    let cache = error.source().unwrap();
    assert!(matches!(
        cache.downcast_ref::<ConfigParamCacheError>(),
        Some(ConfigParamCacheError::Decode { .. })
    ));
    assert!(cache.source().unwrap().is::<serde_json::Error>());
}

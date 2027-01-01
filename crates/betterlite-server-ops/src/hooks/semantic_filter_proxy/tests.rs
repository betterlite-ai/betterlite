#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    HeaderHooks, HeadersContext, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback as _,
    ProxyCallbackSource as _, RequestHooks, StreamingHooks,
};
use rstest::rstest;
use serde_json::Number;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::fmt;

use super::SemanticFilterSlot;
use super::callback::SemanticFilterCallback;
use super::startup::{
    BlockSources, FilterBlockError, filter_config, initialize_from_block, start_semantic_filter,
};
use crate::db_settings_reload::ports::{SemanticFilterConfig, SemanticFilterReload as _};
use crate::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
    SemanticToolFilterSettings, SemanticToolIndex,
};

struct FakeIndex {
    kept: Vec<String>,
    failure: Option<SemanticFilterError>,
    ready: bool,
}

#[async_trait]
impl SemanticToolIndex for FakeIndex {
    fn extract_user_query(&self, _messages: &[JsonValue]) -> String {
        "weather".to_owned()
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        self.failure
            .as_ref()
            .map_or_else(|| Ok(self.kept.clone()), |error| Err(error.clone()))
    }

    async fn indexes_tool(&self, name: &str) -> bool {
        name.starts_with("mcp_")
    }

    async fn is_ready(&self) -> bool {
        self.ready
    }
}

struct FakeRuntime {
    index: Arc<FakeIndex>,
    fails: bool,
    built: Mutex<Vec<SemanticToolFilterSettings>>,
}

impl FakeRuntime {
    fn built(&self) -> Vec<SemanticToolFilterSettings> {
        self.built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl SemanticFilterRuntime for FakeRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        self.built
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(settings.clone());
        if self.fails {
            return Err(SemanticFilterError::Failed("no embedding model".to_owned()));
        }
        let index: Arc<dyn SemanticToolIndex> = Arc::<FakeIndex>::clone(&self.index);
        Ok(index)
    }

    async fn expand_mcp_tools(
        &self,
        tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        Ok(tools.to_vec())
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        names
    }
}

fn fake_index(ready: bool) -> Arc<FakeIndex> {
    Arc::new(FakeIndex {
        kept: vec!["mcp_a".to_owned()],
        failure: None,
        ready,
    })
}

fn runtime(fails: bool) -> Arc<FakeRuntime> {
    Arc::new(FakeRuntime {
        index: fake_index(true),
        fails,
        built: Mutex::new(Vec::new()),
    })
}

fn router(runtime: &Arc<FakeRuntime>) -> Arc<dyn SemanticFilterRuntime> {
    Arc::<FakeRuntime>::clone(runtime)
}

fn hook(index: Arc<FakeIndex>, model: &str) -> Arc<SemanticToolFilterHook> {
    let tool_index: Arc<dyn SemanticToolIndex> = index;
    let filter_runtime: Arc<dyn SemanticFilterRuntime> = runtime(false);
    Arc::new(SemanticToolFilterHook {
        settings: settings(model, 10_usize, 0.3_f64),
        index: tool_index,
        runtime: filter_runtime,
    })
}

fn settings(model: &str, top_k: usize, threshold: f64) -> SemanticToolFilterSettings {
    SemanticToolFilterSettings {
        enabled: true,
        embedding_model: model.to_owned(),
        top_k,
        similarity_threshold: threshold,
    }
}

const fn enabled_config() -> SemanticToolFilterConfig {
    SemanticToolFilterConfig {
        enabled: Some(true),
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    }
}

fn principal() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn request(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn block(fields: Vec<(&str, ConfigValue)>) -> ConfigValue {
    let object: ConfigObject = fields
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    ConfigValue::Object(object)
}

fn reference(variable: &str) -> ConfigValue {
    ConfigValue::Text(format!("os.environ/{variable}"))
}

fn sources(variables: &[(&str, &str)]) -> BlockSources {
    BlockSources {
        secrets: Arc::new(SecretLookup::environment_only()),
        environment: variables
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

#[derive(Clone, Default)]
pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(super) fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .unwrap()
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn capture() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    (captured, set_default(subscriber))
}

#[test]
fn slot_keeps_the_first_hook_on_a_second_add() {
    let (logs, _guard) = capture();
    let slot = SemanticFilterSlot::default();
    let first = hook(fake_index(true), "first");
    assert!(slot.add(Arc::clone(&first)));
    assert!(!slot.add(hook(fake_index(true), "second")));
    assert!(Arc::ptr_eq(&slot.current().unwrap(), &first));
    assert!(logs.text().contains(
        "Custom logger of type SemanticToolFilterHook already exists in callbacks, not adding again"
    ));
}

#[test]
fn slot_remove_all_empties_and_reports_a_held_hook() {
    let slot = SemanticFilterSlot::default();
    assert!(!slot.remove_all());
    assert!(slot.add(hook(fake_index(true), "held")));
    assert!(slot.remove_all());
    assert!(slot.current().is_none());
    assert!(!slot.remove_all());
    assert!(slot.add(hook(fake_index(true), "again")));
    assert_eq!(slot.current().unwrap().settings.embedding_model, "again");
}

#[test]
fn slot_remove_holding_removes_only_the_hook_over_that_index() {
    let slot = SemanticFilterSlot::default();
    let held: Arc<dyn SemanticToolIndex> = fake_index(true);
    let other: Arc<dyn SemanticToolIndex> = fake_index(true);
    assert!(!slot.remove_holding(&held));
    assert!(slot.add(hook(fake_index(true), "reloaded")));
    assert!(!slot.remove_holding(&held));
    assert_eq!(slot.current().unwrap().settings.embedding_model, "reloaded");
    assert!(slot.remove_all());
    let waiting = Arc::new(SemanticToolFilterHook {
        settings: settings("waiting", 10_usize, 0.3_f64),
        index: Arc::clone(&held),
        runtime: runtime(false),
    });
    assert!(slot.add(waiting));
    assert!(!slot.remove_holding(&other));
    assert!(slot.remove_holding(&held));
    assert!(slot.current().is_none());
}

#[tokio::test]
async fn slot_lists_a_callback_only_while_it_holds_a_hook() {
    let slot = SemanticFilterSlot::default();
    assert!(slot.callback().is_none());
    assert!(slot.callbacks().await.is_empty());
    assert!(slot.add(hook(fake_index(true), "listed")));
    assert_eq!(
        slot.callback().unwrap().class_name(),
        "SemanticToolFilterHook"
    );
    let listed = slot.callbacks().await;
    assert_eq!(listed.len(), 1_usize);
    assert_eq!(listed[0].class_name(), "SemanticToolFilterHook");
    assert!(slot.remove_all());
    assert!(slot.callback().is_none());
    assert!(slot.callbacks().await.is_empty());
}

#[rstest]
#[case::empty(None, false)]
#[case::index_not_built(Some(false), false)]
#[case::index_built(Some(true), true)]
#[tokio::test]
async fn slot_is_ready_follows_the_held_index(#[case] held: Option<bool>, #[case] ready: bool) {
    let slot = SemanticFilterSlot::default();
    if let Some(built) = held {
        assert!(slot.add(hook(fake_index(built), "ready")));
    }
    assert_eq!(slot.is_ready().await, ready);
}

#[tokio::test]
async fn slot_rebuild_replaces_the_held_hook_with_the_stored_settings() {
    let slot = SemanticFilterSlot::default();
    let startup = hook(fake_index(true), "startup");
    assert!(slot.add(Arc::clone(&startup)));
    let filter_runtime = runtime(false);
    let stored = SemanticFilterConfig {
        enabled: true,
        embedding_model: Some("stored".to_owned()),
        top_k: Some(4_i64),
        similarity_threshold: Some(0.6_f64),
    };
    assert!(slot.rebuild(&stored, Some(&router(&filter_runtime))).await);
    let held = slot.current().unwrap();
    assert!(!Arc::ptr_eq(&held, &startup));
    assert_eq!(held.settings, settings("stored", 4_usize, 0.6_f64));
    assert_eq!(
        filter_runtime.built(),
        vec![settings("stored", 4_usize, 0.6_f64)]
    );
}

#[tokio::test]
async fn slot_rebuild_of_a_disabled_block_empties_without_building() {
    let slot = SemanticFilterSlot::default();
    assert!(slot.add(hook(fake_index(true), "startup")));
    let filter_runtime = runtime(false);
    let stored = SemanticFilterConfig {
        enabled: false,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(!slot.rebuild(&stored, Some(&router(&filter_runtime))).await);
    assert!(slot.current().is_none());
    assert!(filter_runtime.built().is_empty());
}

#[rstest]
#[case::no_router(false, false)]
#[case::failed_build(true, true)]
#[tokio::test]
async fn slot_rebuild_that_builds_no_hook_leaves_the_slot_empty(
    #[case] with_router: bool,
    #[case] fails: bool,
) {
    let slot = SemanticFilterSlot::default();
    assert!(slot.add(hook(fake_index(true), "startup")));
    let filter_runtime = runtime(fails);
    let shared = router(&filter_runtime);
    let stored = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    let chosen = with_router.then_some(&shared);
    assert!(!slot.rebuild(&stored, chosen).await);
    assert!(slot.current().is_none());
    assert_eq!(filter_runtime.built().len(), usize::from(with_router));
}

#[test]
fn callback_reports_the_hook_class_and_only_its_two_hooks() {
    let callback = SemanticFilterCallback {
        hook: hook(fake_index(true), "flags"),
    };
    assert_eq!(
        callback.overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: false,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: true,
                accepts_call_info: true,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: false,
            },
        }
    );
    assert_eq!(callback.class_name(), "SemanticToolFilterHook");
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(!callback.use_native_lifecycle_hooks());
    assert!(callback.guardrail().is_none());
}

const TOOLS_REQUEST: &str = r#"{"tools": [{"name": "mcp_a"}, {"name": "mcp_b"}, {"type": "function", "function": {"name": "plain"}}], "messages": [{"role": "user", "content": "weather"}]}"#;

#[tokio::test]
async fn callback_pre_call_filters_the_request_in_place() {
    let callback = SemanticFilterCallback {
        hook: hook(fake_index(true), "forward"),
    };
    let mut data = request(TOOLS_REQUEST);
    let answer = callback
        .pre_call(
            &principal(),
            &mut data,
            HookCallType::Known(CallType::Acompletion),
        )
        .await
        .unwrap();
    assert_eq!(answer, PreCallReturn::Unchanged);
    let expected = request(
        r#"{"tools": [{"name": "mcp_a"}, {"type": "function", "function": {"name": "plain"}}], "messages": [{"role": "user", "content": "weather"}], "metadata": {"litellm_semantic_filter_stats": "2->1", "litellm_semantic_filter_tools": "mcp_a"}}"#,
    );
    assert_eq!(data, expected);
}

#[tokio::test]
async fn callback_pre_call_passes_other_call_types_on_unchanged() {
    let callback = SemanticFilterCallback {
        hook: hook(fake_index(true), "skip"),
    };
    let mut data = request(TOOLS_REQUEST);
    let answer = callback
        .pre_call(
            &principal(),
            &mut data,
            HookCallType::Known(CallType::Embedding),
        )
        .await
        .unwrap();
    assert_eq!(answer, PreCallReturn::Unchanged);
    assert_eq!(data, request(TOOLS_REQUEST));
}

#[tokio::test]
async fn callback_pre_call_answers_the_context_window_block_with_400() {
    let index = Arc::new(FakeIndex {
        kept: Vec::new(),
        failure: Some(SemanticFilterError::ContextWindow(
            "the embedding model ran out of context".to_owned(),
        )),
        ready: true,
    });
    let callback = SemanticFilterCallback {
        hook: hook(index, "blocked"),
    };
    let mut data = request(TOOLS_REQUEST);
    let error = callback
        .pre_call(
            &principal(),
            &mut data,
            HookCallType::Known(CallType::Completion),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 400_u16,
            detail: "the embedding model ran out of context".to_owned(),
        }
    );
}

#[rstest]
#[case::stats(
    r#"{"metadata": {"litellm_semantic_filter_stats": "2->1", "litellm_semantic_filter_tools": "mcp_a"}}"#,
    &[("x-litellm-semantic-filter", "2->1"), ("x-litellm-semantic-filter-tools", "mcp_a")]
)]
#[case::no_stats(r#"{"metadata": {}}"#, &[])]
#[tokio::test]
async fn callback_response_headers_are_the_hook_headers(
    #[case] body: &str,
    #[case] expected: &[(&str, &str)],
) {
    let callback = SemanticFilterCallback {
        hook: hook(fake_index(true), "headers"),
    };
    let headers = callback
        .response_headers(
            &request(body),
            &principal(),
            &JsonValue::Null,
            &HeadersContext::default(),
        )
        .await
        .unwrap();
    let wanted: BTreeMap<String, String> = expected
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(headers, wanted);
}

#[rstest]
#[case::absent(None)]
#[case::enabled_missing(Some(SemanticToolFilterConfig {
    enabled: None,
    embedding_model: Some("unused".to_owned()),
    top_k: Some(3_i64),
    similarity_threshold: None,
}))]
#[case::enabled_false(Some(SemanticToolFilterConfig {
    enabled: Some(false),
    embedding_model: None,
    top_k: None,
    similarity_threshold: None,
}))]
#[tokio::test]
async fn startup_skips_a_block_that_is_not_enabled(
    #[case] config: Option<SemanticToolFilterConfig>,
) {
    let (logs, _guard) = capture();
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    start_semantic_filter(config.as_ref(), Some(&router(&filter_runtime)), &slot).await;
    assert!(slot.current().is_none());
    assert!(filter_runtime.built().is_empty());
    let text = logs.text();
    assert!(
        text.contains(
            "Semantic tool filter not configured or not enabled, skipping initialization"
        )
    );
    assert!(!text.contains("Initializing semantic tool filter"));
}

#[rstest]
#[case::defaults(
    enabled_config(),
    settings("text-embedding-3-small", 10_usize, 0.3_f64)
)]
#[case::custom(
    SemanticToolFilterConfig {
        enabled: Some(true),
        embedding_model: Some("embed".to_owned()),
        top_k: Some(7_i64),
        similarity_threshold: Some(0.8_f64),
    },
    settings("embed", 7_usize, 0.8_f64)
)]
#[tokio::test]
async fn startup_registers_the_built_hook(
    #[case] config: SemanticToolFilterConfig,
    #[case] expected: SemanticToolFilterSettings,
) {
    let (logs, _guard) = capture();
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    start_semantic_filter(Some(&config), Some(&router(&filter_runtime)), &slot).await;
    assert_eq!(slot.current().unwrap().settings, expected);
    assert_eq!(filter_runtime.built(), vec![expected]);
    let text = logs.text();
    assert!(text.contains("Initializing semantic tool filter: llm_router=true, config="));
    assert!(text.contains("Semantic tool filter hook registered"));
}

#[rstest]
#[case::no_router(false, false, "Cannot initialize semantic filter: llm_router is None")]
#[case::failed_build(true, true, "Failed to initialize MCP semantic tool filter")]
#[tokio::test]
async fn startup_warns_when_no_hook_comes_back(
    #[case] with_router: bool,
    #[case] fails: bool,
    #[case] cause: &str,
) {
    let (logs, _guard) = capture();
    let filter_runtime = runtime(fails);
    let shared = router(&filter_runtime);
    let slot = SemanticFilterSlot::default();
    start_semantic_filter(
        Some(&enabled_config()),
        with_router.then_some(&shared),
        &slot,
    )
    .await;
    assert!(slot.current().is_none());
    let text = logs.text();
    assert!(text.contains(&format!("llm_router={with_router}")));
    assert!(text.contains(cause));
    assert!(text.contains("Semantic tool filter hook was configured but failed to initialize"));
    assert!(!text.contains("Semantic tool filter hook registered"));
}

#[tokio::test]
async fn startup_keeps_a_hook_the_slot_already_holds() {
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    let held = hook(fake_index(true), "held");
    assert!(slot.add(Arc::clone(&held)));
    start_semantic_filter(
        Some(&enabled_config()),
        Some(&router(&filter_runtime)),
        &slot,
    )
    .await;
    assert!(Arc::ptr_eq(&slot.current().unwrap(), &held));
    assert_eq!(filter_runtime.built().len(), 1_usize);
}

#[tokio::test]
async fn startup_reads_the_config_block() {
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    let raw = block(vec![
        ("enabled", ConfigValue::Bool(true)),
        ("embedding_model", ConfigValue::Text("embed".to_owned())),
        ("top_k", ConfigValue::Number(Number::from(5_i64))),
        (
            "similarity_threshold",
            ConfigValue::Number(Number::from_f64(0.55_f64).unwrap()),
        ),
        ("unrelated", ConfigValue::List(Vec::new())),
    ]);
    let filter_router = router(&filter_runtime);
    initialize_from_block(Some(&raw), &sources(&[]), Some(&filter_router), &slot).await;
    assert_eq!(
        slot.current().unwrap().settings,
        settings("embed", 5_usize, 0.55_f64)
    );
}

#[rstest]
#[case::absent(None)]
#[case::null(Some(ConfigValue::Null))]
#[case::disabled(Some(block(vec![("enabled", ConfigValue::Bool(false))])))]
#[tokio::test]
async fn startup_block_without_enabled_true_builds_nothing(#[case] raw: Option<ConfigValue>) {
    let (logs, _guard) = capture();
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    let filter_router = router(&filter_runtime);
    initialize_from_block(raw.as_ref(), &sources(&[]), Some(&filter_router), &slot).await;
    assert!(slot.current().is_none());
    assert!(filter_runtime.built().is_empty());
    assert!(!logs.text().contains("Semantic filter init failed"));
}

#[tokio::test]
async fn startup_block_null_fields_keep_the_hook_defaults() {
    let raw = block(vec![
        ("enabled", ConfigValue::Bool(true)),
        ("embedding_model", ConfigValue::Null),
        ("top_k", ConfigValue::Null),
        ("similarity_threshold", ConfigValue::Null),
    ]);
    assert_eq!(
        filter_config(&raw, &sources(&[])).await.unwrap(),
        enabled_config()
    );
}

#[tokio::test]
async fn startup_block_reads_environment_references() {
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    let raw = block(vec![
        ("enabled", reference("FILTER_ON")),
        ("embedding_model", reference("EMBED_MODEL")),
        ("top_k", reference("FILTER_TOP_K")),
        ("similarity_threshold", reference("FILTER_THRESHOLD")),
    ]);
    let environment = sources(&[
        ("FILTER_ON", "true"),
        ("EMBED_MODEL", "embed-env"),
        ("FILTER_TOP_K", " 7 "),
        ("FILTER_THRESHOLD", "0.45"),
    ]);
    let filter_router = router(&filter_runtime);
    initialize_from_block(Some(&raw), &environment, Some(&filter_router), &slot).await;
    assert_eq!(
        slot.current().unwrap().settings,
        settings("embed-env", 7_usize, 0.45_f64)
    );
}

#[tokio::test]
async fn startup_block_reads_an_environment_flag_for_enabled() {
    let raw = block(vec![("enabled", reference("FILTER_ON"))]);
    let parsed = filter_config(&raw, &sources(&[("FILTER_ON", "on")]))
        .await
        .unwrap();
    assert_eq!(parsed, enabled_config());
}

#[rstest]
#[case::unset(&[])]
#[case::empty(&[("EMBED_MODEL", ""), ("FILTER_TOP_K", ""), ("FILTER_THRESHOLD", "")])]
#[case::blank_model(&[("EMBED_MODEL", "  ")])]
#[tokio::test]
async fn startup_block_unset_or_empty_references_keep_the_defaults(
    #[case] variables: &[(&str, &str)],
) {
    let raw = block(vec![
        ("enabled", ConfigValue::Bool(true)),
        ("embedding_model", reference("EMBED_MODEL")),
        ("top_k", reference("FILTER_TOP_K")),
        ("similarity_threshold", reference("FILTER_THRESHOLD")),
    ]);
    let parsed = filter_config(&raw, &sources(variables)).await.unwrap();
    assert_eq!(parsed, enabled_config());
}

#[rstest]
#[case::top_k_word("top_k", "many", "environment variable FILTER_VALUE must be a number")]
#[case::top_k_fraction("top_k", "2.5", "environment variable FILTER_VALUE must be a number")]
#[case::threshold_word(
    "similarity_threshold",
    "high",
    "environment variable FILTER_VALUE must be a number"
)]
#[case::threshold_overflow(
    "similarity_threshold",
    "1e999",
    "environment variable FILTER_VALUE must be a number"
)]
#[case::enabled_word("enabled", "maybe", "environment variable FILTER_VALUE must be a bool")]
#[case::model_bool(
    "embedding_model",
    "true",
    "litellm_settings.mcp_semantic_tool_filter.embedding_model must be a string"
)]
#[tokio::test]
async fn startup_block_bad_environment_value_fails_the_step(
    #[case] key: &str,
    #[case] text: &str,
    #[case] message: &str,
) {
    let raw = block(vec![
        ("enabled", ConfigValue::Bool(true)),
        (key, reference("FILTER_VALUE")),
    ]);
    let environment = sources(&[("FILTER_VALUE", text)]);
    assert_eq!(
        filter_config(&raw, &environment)
            .await
            .unwrap_err()
            .to_string(),
        message
    );
    let (logs, _guard) = capture();
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    let filter_router = router(&filter_runtime);
    initialize_from_block(Some(&raw), &environment, Some(&filter_router), &slot).await;
    assert!(slot.current().is_none());
    assert!(
        logs.text()
            .contains(&format!("Semantic filter init failed: {message}"))
    );
}

#[rstest]
#[case::not_a_mapping(ConfigValue::Text("on".to_owned()), FilterBlockError::NotMapping)]
#[case::enabled_text(
    block(vec![("enabled", ConfigValue::Text("true".to_owned()))]),
    FilterBlockError::Field { field: "enabled", expected: "a boolean" }
)]
#[case::model_number(
    block(vec![("enabled", ConfigValue::Bool(true)), ("embedding_model", ConfigValue::Number(Number::from(3_i64)))]),
    FilterBlockError::Field { field: "embedding_model", expected: "a string" }
)]
#[case::top_k_fraction(
    block(vec![("enabled", ConfigValue::Bool(true)), ("top_k", ConfigValue::Number(Number::from_f64(2.5_f64).unwrap()))]),
    FilterBlockError::Field { field: "top_k", expected: "an integer" }
)]
#[case::top_k_text(
    block(vec![("enabled", ConfigValue::Bool(true)), ("top_k", ConfigValue::Text("5".to_owned()))]),
    FilterBlockError::Field { field: "top_k", expected: "an integer" }
)]
#[case::threshold_text(
    block(vec![("enabled", ConfigValue::Bool(true)), ("similarity_threshold", ConfigValue::Text("high".to_owned()))]),
    FilterBlockError::Field { field: "similarity_threshold", expected: "a number" }
)]
#[tokio::test]
async fn startup_block_of_the_wrong_type_fails_the_step(
    #[case] raw: ConfigValue,
    #[case] expected: FilterBlockError,
) {
    let error = filter_config(&raw, &sources(&[])).await.unwrap_err();
    assert_eq!(error.to_string(), expected.to_string());
    let (logs, _guard) = capture();
    let filter_runtime = runtime(false);
    let slot = SemanticFilterSlot::default();
    let filter_router = router(&filter_runtime);
    initialize_from_block(Some(&raw), &sources(&[]), Some(&filter_router), &slot).await;
    assert!(slot.current().is_none());
    assert!(filter_runtime.built().is_empty());
    assert!(
        logs.text()
            .contains(&format!("Semantic filter init failed: {expected}"))
    );
}

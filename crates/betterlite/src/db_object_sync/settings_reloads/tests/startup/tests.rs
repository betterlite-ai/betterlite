#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_core::api::messages_native_execute::dispatch::MessagesExecutionContinuation;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryRequest;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::pipeline::{MessagesEntryOutcome, execute};
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest, MessagesEntrySeams, PreRequestHook,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    ProviderLookup, ProviderResolution, ResolvedTarget,
};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server::proxy_logging::state::callbacks;
use betterlite_server_guardrails::guardrails::callback_caps::traits::PreCallReturn;
use betterlite_server_ops::db_settings_reload::ports::{
    SemanticFilterConfig, SemanticFilterReload as _, WebsearchInterception as _,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::task::yield_now;
use tokio::time::timeout;

use super::support::{FakeRuntime, Harness, dual_cache};
use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;

const ENABLED: &str = r#"{"websearch_interception_params":{"enabled":true,"max_agentic_loops":3},"mcp_semantic_tool_filter":{"enabled":true}}"#;
const DISABLED: &str = r#"{"websearch_interception_params":{"enabled":false},"mcp_semantic_tool_filter":{"enabled":false}}"#;
const WEBSEARCH_ENABLED: &str =
    r#"{"websearch_interception_params":{"enabled":true,"max_agentic_loops":3}}"#;

#[rstest]
#[case::disable(DISABLED, 0, 1)]
#[case::replace(ENABLED, 2, 2)]
#[tokio::test]
async fn database_updates_startup_callbacks(
    #[case] settings: &str,
    #[case] count: usize,
    #[case] builds: usize,
) {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(Arc::clone(&router))).await;
    harness.websearch.apply(Some(&WebsearchParams::default()));
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: Some("startup".to_owned()),
        top_k: None,
        similarity_threshold: None,
    };
    assert!(
        harness
            .semantic_filter
            .rebuild(&config, Some(&router))
            .await
    );
    assert_eq!(
        callbacks::callbacks(harness.logging.as_ref()).await.len(),
        2
    );
    harness.database().seed_litellm(settings).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_semantic_filter().await;
    reloads.reload_websearch_interception().await;
    assert_eq!(runtime.builds(), builds);
    assert_eq!(
        callbacks::callbacks(harness.logging.as_ref()).await.len(),
        count
    );
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

#[tokio::test]
async fn unchanged_reload_uses_request_time_index_readiness() {
    let runtime = Arc::new(FakeRuntime::new(false));
    runtime.ready.store(false, Ordering::SeqCst);
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    harness.database().seed_litellm(ENABLED).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_semantic_filter().await;
    assert!(!harness.semantic_filter.is_ready().await);
    reloads.reload_semantic_filter().await;
    assert_eq!(runtime.builds(), 2);
    reloads
        .config_cache
        .evict("litellm_settings")
        .await
        .unwrap();
    let mut session = harness.database().handle.store.session().await.unwrap();
    let transaction = session.transaction().await.unwrap();
    transaction
        .batch_execute(r#"LOCK TABLE "LiteLLM_Config" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    {
        let reload = reloads.reload_semantic_filter();
        tokio::pin!(reload);
        assert!(reload.as_mut().now_or_never().is_none());
        yield_now().await;
        assert!(reload.as_mut().now_or_never().is_none());
        index_tools(&harness).await;
        assert!(runtime.ready.load(Ordering::SeqCst));
        transaction.rollback().await.unwrap();
        drop(session);
        reload.await;
    };
    assert!(harness.semantic_filter.is_ready().await);
    assert_eq!(runtime.builds(), 2);
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

async fn index_tools(harness: &Harness) {
    let listed = callbacks::callbacks(harness.logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut request: RequestObject = serde_json::from_str(
        r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy"}],"input":"weather"}"#,
    )
    .unwrap();
    listed[0]
        .pre_call(&principal, &mut request, CallType::Aresponses)
        .await
        .unwrap();
}

#[tokio::test]
async fn intercepts_native_bedrock_web_search() {
    let harness = Harness::start(None).await;
    harness.database().seed_litellm(ENABLED).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_websearch_interception().await;
    let listed = callbacks::callbacks(harness.logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut request: RequestObject = serde_json::from_str(
        r#"{"model":"bedrock/anthropic.claude-v2","tools":[{"type":"web_search_20250305","name":"web_search"}],"stream":true}"#,
    ).unwrap();
    let result = listed[0]
        .pre_call(&principal, &mut request, CallType::Completion)
        .await
        .unwrap();
    let PreCallReturn::Data(changed) = result else {
        panic!("native tool was not rewritten");
    };
    assert!(!changed.contains_key("litellm_params"));
    let tool = &changed["tools"][0];
    assert_eq!(
        tool.pointer("/function/name").unwrap(),
        "litellm_web_search"
    );
    assert_eq!(changed["stream"], false);
    assert_eq!(changed["_websearch_interception_emit_native_blocks"], true);
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

#[tokio::test]
async fn messages_proxy_callback_defers_rewriting_to_deployment_selection() {
    let harness = Harness::unconnected(None);
    harness.websearch.apply(Some(&WebsearchParams::default()));
    let listed = callbacks::callbacks(harness.logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut request: RequestObject = serde_json::from_str(
        r#"{"model":"claude-search","tools":[{"type":"web_search_20250305","name":"web_search"}],"stream":true}"#,
    )
    .unwrap();
    let skipped = listed[0]
        .pre_call(&principal, &mut request, CallType::AnthropicMessages)
        .await
        .unwrap();
    assert_eq!(skipped, PreCallReturn::Unchanged);
    assert_eq!(request["model"], "claude-search");
    assert_eq!(request["tools"][0]["type"], "web_search_20250305");
}

struct MessagesCache;

impl CacheControlHook for MessagesCache {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        Ok(CacheControlOutcome {
            messages: request.messages.to_vec(),
            system: request.system.cloned(),
        })
    }
}

struct FixedResolver {
    provider: Option<&'static str>,
}

impl ProviderResolution for FixedResolver {
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        self.provider.map(|name| ResolvedTarget {
            model: lookup.model.unwrap_or_default().to_owned(),
            provider: name.to_owned(),
            api_base: None,
        })
    }
}

fn messages_request(model: &str) -> MessagesEntryRequest {
    let messages: Vec<DecisionJson> =
        serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    let tools: Vec<DecisionJson> =
        serde_json::from_str(r#"[{"type":"web_search_20250305","name":"web_search"}]"#).unwrap();
    MessagesEntryRequest {
        max_tokens: 32,
        messages,
        model: model.to_owned(),
        metadata: None,
        stop_sequences: None,
        stream: Some(true),
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        tools: Some(tools),
        top_k: None,
        top_p: None,
        api_key: None,
        api_base: None,
        client: None,
        custom_llm_provider: None,
        kwargs: IndexMap::new(),
    }
}

async fn dispatch_search(
    harness: &Harness,
    provider: Option<&'static str>,
) -> Box<MessagesExecutionContinuation> {
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_websearch_interception().await;
    reloads.shutdown().await.unwrap();
    let hook: Arc<dyn PreRequestHook> = Arc::<WebsearchCallbacks>::clone(&harness.websearch);
    let hooks = [hook];
    let resolver = FixedResolver { provider };
    let seams = MessagesEntrySeams {
        cache: &MessagesCache,
        provider_resolution: &resolver,
        pre_request_hooks: &hooks,
        search_short_circuits: &[],
        interceptors: &[],
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    };
    let outcome = execute(messages_request("claude-search"), &seams)
        .await
        .unwrap();
    let MessagesEntryOutcome::Dispatch(continuation) = outcome else {
        panic!("the request did not reach dispatch");
    };
    continuation
}

#[tokio::test]
async fn messages_intercept_native_bedrock_web_search_after_deployment_selection() {
    let harness = Harness::start(None).await;
    harness.database().seed_litellm(WEBSEARCH_ENABLED).await;
    let continuation = dispatch_search(&harness, Some("bedrock")).await;
    assert_eq!(
        continuation.dispatch.custom_llm_provider.as_deref(),
        Some("bedrock")
    );
    assert_eq!(continuation.dispatch.stream, Some(false));
    let tools = continuation.dispatch.tools.expect("tools remain");
    let tool = serde_json::to_value(&tools[0]).unwrap();
    assert_eq!(
        tool.pointer("/name").and_then(|value| value.as_str()),
        Some("litellm_web_search")
    );
    assert_eq!(
        continuation
            .dispatch
            .kwargs
            .get("_websearch_interception_converted_stream"),
        Some(&DecisionJson::Bool(true))
    );
    assert_eq!(
        continuation
            .dispatch
            .kwargs
            .get("_websearch_interception_emit_native_blocks"),
        Some(&DecisionJson::Bool(true))
    );
    assert_eq!(
        continuation.dispatch.kwargs.get("max_agentic_loops"),
        Some(&DecisionJson::Number(serde_json::Number::from(3_u32)))
    );
    assert!(!continuation.dispatch.kwargs.contains_key("litellm_params"));
    harness.close().await;
}

#[rstest]
#[case::unresolved(None)]
#[case::disabled(Some("anthropic"))]
#[tokio::test]
async fn messages_pre_request_hook_skips_unresolved_or_disabled_providers(
    #[case] provider: Option<&'static str>,
) {
    let harness = Harness::start(None).await;
    harness.database().seed_litellm(WEBSEARCH_ENABLED).await;
    let continuation = dispatch_search(&harness, provider).await;
    assert_eq!(
        continuation.dispatch.custom_llm_provider.as_deref(),
        provider
    );
    assert_eq!(continuation.dispatch.stream, Some(true));
    let tools = continuation.dispatch.tools.expect("tools remain");
    let tool = serde_json::to_value(&tools[0]).unwrap();
    assert_eq!(
        tool.pointer("/name").and_then(|value| value.as_str()),
        Some("web_search")
    );
    assert_eq!(
        tool.pointer("/type").and_then(|value| value.as_str()),
        Some("web_search_20250305")
    );
    assert!(
        !continuation
            .dispatch
            .kwargs
            .contains_key("_websearch_interception_converted_stream")
    );
    harness.close().await;
}

#[tokio::test]
async fn semantic_rebuild_does_not_wait_for_index_readiness() {
    let runtime = Arc::new(FakeRuntime::new(false));
    runtime.stalled.store(true, Ordering::SeqCst);
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    harness.database().seed_litellm(ENABLED).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    timeout(Duration::from_secs(2), reloads.reload_semantic_filter())
        .await
        .unwrap();
    assert_eq!(runtime.builds(), 1);
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

#[tokio::test]
async fn stalled_semantic_index_does_not_block_a_websearch_reload() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    harness.database().seed_litellm(ENABLED).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_semantic_filter().await;
    assert_eq!(runtime.builds(), 1);
    runtime.stalled.store(true, Ordering::SeqCst);
    reloads
        .config_cache
        .evict("litellm_settings")
        .await
        .unwrap();
    timeout(
        Duration::from_secs(2),
        reloads.reload_websearch_interception(),
    )
    .await
    .unwrap();
    assert!(harness.websearch.is_registered());
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

#[tokio::test]
async fn stalled_semantic_readiness_is_bounded_and_rebuilds() {
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let harness = Harness::start(Some(router)).await;
    harness.database().seed_litellm(ENABLED).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    reloads.reload_semantic_filter().await;
    assert_eq!(runtime.builds(), 1);
    runtime.stalled.store(true, Ordering::SeqCst);
    reloads.reloader.lock().await.semantic_readiness_timeout = Duration::from_millis(50);
    let (logs, _guard) = capture_logs();
    timeout(Duration::from_secs(2), reloads.reload_semantic_filter())
        .await
        .unwrap();
    assert_eq!(runtime.builds(), 2);
    assert!(logs.contents().contains(
        "Semantic filter settings unchanged, but hook is missing or uninitialized. Reinitializing."
    ));
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

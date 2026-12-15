#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_server::proxy_logging::state::callbacks;
use betterlite_server_guardrails::guardrails::callback_caps::traits::PreCallReturn;
use betterlite_server_ops::db_settings_reload::ports::{
    SemanticFilterConfig, SemanticFilterReload as _, WebsearchInterception as _,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::task::yield_now;

use super::support::{FakeRuntime, Harness, dual_cache, json};

const ENABLED: &str = r#"{"websearch_interception_params":{"enabled":true,"max_agentic_loops":3},"mcp_semantic_tool_filter":{"enabled":true}}"#;
const DISABLED: &str = r#"{"websearch_interception_params":{"enabled":false},"mcp_semantic_tool_filter":{"enabled":false}}"#;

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
    assert!(!harness.semantic_filter.is_ready());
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
    assert!(harness.semantic_filter.is_ready());
    assert_eq!(runtime.builds(), 2);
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

#[rstest]
#[case::completion(CallType::Completion, "/function/name")]
#[case::anthropic(CallType::AnthropicMessages, "/name")]
#[tokio::test]
async fn intercepts_native_bedrock_web_search(#[case] call_type: CallType, #[case] name: &str) {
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
        .pre_call(&principal, &mut request, call_type)
        .await
        .unwrap();
    let PreCallReturn::Data(changed) = result else {
        panic!("native tool was not rewritten");
    };
    assert!(!changed.contains_key("litellm_params"));
    let tool = &changed["tools"][0];
    assert_eq!(tool.pointer(name).unwrap(), "litellm_web_search");
    assert_eq!(changed["stream"], false);
    assert_eq!(changed["_websearch_interception_emit_native_blocks"], true);
    if call_type == CallType::AnthropicMessages {
        assert_eq!(changed["max_agentic_loops"], 3_u32);
    }
    harness.close().await;
}

#[rstest]
#[case::unresolved("unknown")]
#[case::disabled("anthropic/claude-3")]
#[tokio::test]
async fn messages_preserve_params_and_skip_unresolved_or_disabled_providers(#[case] model: &str) {
    let harness = Harness::unconnected(None);
    harness.websearch.apply(Some(&WebsearchParams::default()));
    let listed = callbacks::callbacks(harness.logging.as_ref()).await;
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut request: RequestObject =
        serde_json::from_str(r#"{"tools":[{"type":"web_search_20250305","name":"web_search"}]}"#)
            .unwrap();
    let messages = CallType::AanthropicMessages;
    let callback = &listed[0];
    request.insert("model".to_owned(), JsonValue::String(model.to_owned()));
    let skipped = callback
        .pre_call(&principal, &mut request, messages)
        .await
        .unwrap();
    assert_eq!(skipped, PreCallReturn::Unchanged);
    let params = json(r#"{"custom_llm_provider":"bedrock","extra":true}"#);
    request.insert("litellm_params".to_owned(), params.clone());
    let result = callback
        .pre_call(&principal, &mut request, messages)
        .await
        .unwrap();
    let PreCallReturn::Data(changed) = result else {
        panic!("Bedrock tool was not rewritten");
    };
    assert_eq!(changed["litellm_params"], params);
}

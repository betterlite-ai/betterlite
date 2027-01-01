#![cfg(test)]

use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailSkipDefaults, HookRequest, InputCall,
};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_guardrails::unified_dispatch::registry::ResponseKind;
use rstest::rstest;

use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_guardrails::guardrail_translation::BaseTranslation as _;

use crate::guardrails::unified_guardrail::other_adapters::RerankTranslation;
use crate::guardrails::unified_guardrail::other_adapters::google_genai::GoogleGenAiTranslation;
use crate::guardrails::unified_guardrail::other_adapters::mcp::{McpTranslation, PostCall};
use crate::guardrails::unified_guardrail::tests::support::{
    FakeGuardrail, SpanLog, applied, blocked, cache, hooked, hooks, no_call, object, principal,
    to_run, value,
};

fn masked() -> GuardrailValue {
    GuardrailValue::Text(String::from("[masked]"))
}

#[tokio::test]
async fn rerank_masks_the_query_and_leaves_the_scores() {
    let guardrail = FakeGuardrail::masking();
    let mut data = object(r#"{"model": "rerank-v3", "query": "secret", "documents": ["a"]}"#);
    let rerank = RerankTranslation;
    rerank
        .process_input_messages(&mut data, &applied(&guardrail), None)
        .await
        .unwrap();
    assert_eq!(data.get("query"), Some(&masked()));
    assert_eq!(
        guardrail.seen()[0].inputs.model.as_deref(),
        Some("rerank-v3")
    );
    let response = value(r#"{"results": [{"index": 0, "relevance_score": 0.5}]}"#);
    let checked = rerank
        .process_output_response(response.clone(), &applied(&guardrail), no_call())
        .await
        .unwrap();
    assert_eq!(checked, response);
    assert_eq!(guardrail.seen().len(), 1);
}

#[tokio::test]
async fn rerank_failure_is_the_guardrail_failure() {
    let guardrail = FakeGuardrail::failing(blocked());
    let mut data = object(r#"{"query": "secret"}"#);
    let failure = RerankTranslation
        .process_input_messages(&mut data, &applied(&guardrail), None)
        .await
        .unwrap_err();
    assert_eq!(failure, blocked());
}

#[test]
fn adapters_keep_the_trait_defaults() {
    let data = object(r#"{"tools": [{"type": "function", "function": {"name": "lookup"}}]}"#);
    let response = value(r#"{"results": []}"#);
    let rerank: RerankTranslation = RerankTranslation;
    let genai: GoogleGenAiTranslation = GoogleGenAiTranslation;
    let mcp: McpTranslation = McpTranslation;
    assert!(rerank.extract_request_tool_names(&data).is_empty());
    let tool_calls = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    assert!(genai.get_structured_messages(&data, &tool_calls).is_none());
    assert!(mcp.get_streaming_scan_key(&[]).is_none());
    assert!(mcp.build_block_sse_chunks(&blocked(), true, None).is_none());
    assert!(genai.build_stream_error_items(&blocked(), None).is_none());
    assert_eq!(rerank.post_call_hook_response(response.clone()), response);
}

#[rstest]
#[case::input("pre_mcp_call")]
#[case::output("post_mcp_call")]
#[tokio::test]
async fn mcp_block_keeps_the_decision(#[case] mode: &str) {
    use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
    let spans = Arc::new(SpanLog::default());
    let service = hooks(&spans, GuardrailSkipDefaults::default());
    let run = to_run(&FakeGuardrail::failing(blocked()), hooked(mode));
    let mut data = object(
        r#"{"mcp_tool_name":"echo","mcp_arguments":{"query":"secret"},"litellm_metadata":{}}"#,
    );
    let request = HookRequest {
        data: &mut data,
        user_api_key_dict: &object(r#"{"request_route":"/v1/chat/completions"}"#),
        principal: &principal(),
        tool_calls: Arc::new(cache()),
        logging_obj: None,
        logging_call_type: Some(CallType::Completion),
    };
    let failure = if mode == "pre_mcp_call" {
        let input = InputCall {
            guardrail: Some(&run),
            request,
            call_type: HookCallType::Known(CallType::CallMcpTool),
        };
        service.pre_call(input).await.unwrap_err()
    } else {
        let response = CallResponse {
            kind: ResponseKind::Other,
            body: value(r#"{"content":[{"type":"text","text":"secret"}]}"#),
        };
        service
            .post_call_success(
                Some(&run),
                request,
                PostCall(response, GuardrailEventHooks::PostMcpCall),
            )
            .await
            .unwrap_err()
    };
    assert_eq!(failure, blocked());
    assert_eq!(run.guardrail.seen_texts(), [vec!["secret"]]);
    let snapshot = serde_json::to_value(data).unwrap();
    let records = &snapshot["litellm_metadata"]["standard_logging_guardrail_information"];
    assert_eq!(records.as_array().unwrap().len(), 1);
    assert_eq!(records[0]["guardrail_status"], "guardrail_intervened");
}

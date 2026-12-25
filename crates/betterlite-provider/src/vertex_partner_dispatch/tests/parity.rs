#![cfg(test)]

use std::sync::Arc;

use betterlite_streaming::stream_chunk_shaping::records::GenericChunk;
use rstest::rstest;

use super::EXCHANGE_TIMEOUT;
use super::capture::captured_body;
use super::success::{encode_reply, invoke};
use super::{client, input, object, production_handlers, seed_credentials};
use crate::live_catalog::LiveCatalog;
use crate::vertex_partner_dispatch::VertexPartnerInput;
use crate::vertex_partner_dispatch::compatible::llama_reply;
use crate::vertex_partner_dispatch::completion;
use crate::vertex_partner_dispatch::error::VertexPartnerCompletionError;
use tokio::time::timeout;

async fn captured(mut request: VertexPartnerInput, response: &str) -> (String, String) {
    request.messages = serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let (result, mut tasks) = invoke(request, response.to_owned(), 200).await;
    let (_, encoded) = encode_reply(result.unwrap()).await;
    let upstream = timeout(EXCHANGE_TIMEOUT, tasks.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    (encoded, upstream)
}

#[tokio::test]
async fn openai_stream_preserves_tool_calls() {
    let wire = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_weather","type":"function","function":{"name":"weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}]}"#;
    let response = format!("data: {wire}\n\ndata: [DONE]\n\n");
    let (reply, request) = captured(
        input("meta/llama-3.3-70b-instruct-maas", r#"{"stream":true}"#),
        &response,
    )
    .await;
    let parsed = object(&reply);
    assert_eq!(
        parsed["choices"][0]["delta"]["tool_calls"][0]["id"],
        "call_weather"
    );
    assert_eq!(
        parsed["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
        "weather"
    );
    assert_eq!(
        parsed["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
        r#"{"city":"Paris"}"#
    );
    assert_eq!(captured_body(&request)["stream"], true);
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer partner-token")
    );
}

#[test]
fn llama_delta_keeps_provider_fields() {
    let generic: GenericChunk = serde_json::from_str(r#"{"text":"hello","is_finished":false,"finish_reason":"","provider_specific_fields":{"signature":"opaque","reasoning_content":"thought","reasoning":"provider value"}}"#).unwrap();
    let reply = llama_reply(generic, Some(String::from("llama"))).unwrap();
    let encoded = serde_json::to_string(&reply).unwrap();
    let parsed = object(&encoded);
    assert_eq!(parsed["choices"][0]["delta"]["signature"], "opaque");
    assert_eq!(parsed["choices"][0]["delta"]["reasoning"], "provider value");
    assert_eq!(
        parsed["choices"][0]["delta"]["reasoning_content"],
        "thought"
    );
}

#[tokio::test]
async fn claude_restores_tool_names_and_forwards_metadata() {
    let mut request = input(
        "claude-sonnet-4-6",
        r#"{"tools":[{"type":"custom","name":"lookup.weather","description":"weather","input_schema":{"type":"object","properties":{}}}]}"#,
    );
    request.litellm_params = object(r#"{"metadata":{"user_id":"person-123"}}"#);
    let wire = r#"{"id":"msg_tool","type":"message","role":"assistant","content":[{"type":"tool_use","id":"call_weather","name":"lookup_weather","input":{"city":"Paris"}}],"model":"claude-sonnet-4-6","stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}"#;
    let (reply, upstream) = captured(request, wire).await;
    let body = captured_body(&upstream);
    assert_eq!(body["tools"][0]["name"], "lookup_weather");
    assert_eq!(body["metadata"]["user_id"], "person-123");
    assert!(reply.contains(r#""name":"lookup.weather""#));
    assert!(!reply.contains("lookup_weather"));
}

#[rstest]
#[case::keep(false)]
#[case::drop(true)]
#[tokio::test]
async fn claude_honors_drop_params(#[case] drop: bool) {
    let mut request = input("claude-3-haiku-20240307", r#"{"speed":"fast"}"#);
    request
        .litellm_params
        .insert("drop_params".to_owned(), serde_json::json!(drop));
    if drop {
        let wire = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}],"model":"claude-3-haiku-20240307","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}"#;
        let (_, upstream) = captured(request, wire).await;
        assert!(!upstream.contains("speed"));
    } else {
        let handlers = production_handlers();
        seed_credentials(&handlers);
        let error = completion(
            request,
            &LiveCatalog::bundled_map(Arc::default()).load(),
            &handlers,
            &client(),
        )
        .await
        .err()
        .unwrap();
        let VertexPartnerCompletionError::Execute(source) = error else {
            panic!("the provider's handler rejects the speed key");
        };
        assert!(source.message.contains("speed"));
    }
}

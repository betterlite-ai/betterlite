use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks::{
    DuringCall, PostCall, PreCall,
};
use betterlite_guardrails::guardrail_message_scope::StreamItem;

use crate::enkryptai::hooks as guardrail_hooks;

use super::{guardrail, ok_reply, parse_value, payload, raised_message, serve};

#[tokio::test]
async fn enkryptai_hooks_pre_call_and_moderation_inspect_message_texts() {
    let bodies = [
        r#"{"summary":{},"details":{}}"#,
        r#"{"summary":{"prompt_injection":1},"details":{"prompt_injection":{"score":0.8}}}"#,
    ];
    let (base, state, _server) = serve(Vec::from(bodies.map(ok_reply))).await;
    let guardrail = guardrail(&base);
    let mut data: BTreeMap<String, GuardrailValue> = serde_json::from_str(
        r#"{"messages":[{"role":"user","content":"hello"},{"role":"user","content":7}]}"#,
    )
    .unwrap();
    let request_texts = guardrail_hooks::message_texts(&data);
    guardrail_hooks::inspect_for_event(&guardrail, &mut data, PreCall, request_texts, false)
        .await
        .unwrap();
    let moderation_texts = guardrail_hooks::message_texts(&data);
    let moderation_error = guardrail_hooks::inspect_for_event(
        &guardrail,
        &mut data,
        DuringCall,
        moderation_texts,
        false,
    )
    .await
    .unwrap_err();
    assert!(raised_message(moderation_error).contains("PROMPT_INJECTION"));
    let captured = state.captured.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    assert_eq!(payload(&captured[0]).text, "hello");
    assert_eq!(payload(&captured[1]).text, "hello");
}

#[tokio::test]
async fn enkryptai_hooks_post_call_inspects_assistant_text() {
    let bodies = [
        r#"{"summary":{},"details":{}}"#,
        r#"{"summary":{"jailbreak":1},"details":{"jailbreak":{"score":0.9}}}"#,
    ];
    let (base, state, _server) = serve(Vec::from(bodies.map(ok_reply))).await;
    let guardrail = guardrail(&base);
    let response =
        parse_value(r#"{"object":"chat.completion","choices":[{"message":{"content":"there"}}]}"#);
    guardrail_hooks::async_post_call_success_hook(&guardrail, &mut BTreeMap::new(), &response)
        .await
        .unwrap();
    let post_call_error =
        guardrail_hooks::async_post_call_success_hook(&guardrail, &mut BTreeMap::new(), &response)
            .await
            .unwrap_err();
    assert!(raised_message(post_call_error).contains("JAILBREAK"));
    let captured = state.captured.lock().unwrap().clone();
    let texts: Vec<String> = captured.iter().map(|item| payload(item).text).collect();
    assert_eq!(texts.join(","), "there,there");
}

#[tokio::test]
async fn enkryptai_hooks_stream_inspects_assistant_text() {
    let bodies = [
        r#"{"summary":{},"details":{}}"#,
        r#"{"summary":{"bias":1},"details":{"bias":{"bias_detected":true}}}"#,
    ];
    let (base, state, _server) = serve(Vec::from(bodies.map(ok_reply))).await;
    let guardrail = guardrail(&base);
    let chunks = [
        StreamItem::Json(parse_value(r#"{"choices":[{"delta":{"content":"he"}}]}"#)),
        StreamItem::Json(parse_value(r#"{"choices":[{"delta":{"content":"llo"}}]}"#)),
    ];
    guardrail_hooks::inspect_for_event(
        &guardrail,
        &mut BTreeMap::new(),
        PostCall,
        guardrail_hooks::stream_texts(&chunks),
        true,
    )
    .await
    .unwrap();
    let stream_error = guardrail_hooks::inspect_for_event(
        &guardrail,
        &mut BTreeMap::new(),
        PostCall,
        guardrail_hooks::stream_texts(&chunks),
        true,
    )
    .await
    .unwrap_err();
    assert!(raised_message(stream_error).contains("BIAS"));
    let captured = state.captured.lock().unwrap().clone();
    let texts: Vec<String> = captured.iter().map(|item| payload(item).text).collect();
    assert_eq!(texts.join(","), "hello,hello");
}

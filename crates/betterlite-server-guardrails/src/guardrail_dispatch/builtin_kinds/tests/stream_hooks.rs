use super::{BEDROCK_BLOCK_RESPONSE, bedrock_guardrail};
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::VendorStream;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use std::collections::BTreeMap;
use tokio::sync::mpsc;

const FLAGGED_CHUNK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"flagged content"}}]}"#;
const STOP_CHUNK: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;

async fn stream_through(extra: &str) -> (Result<bool, GuardrailFailure>, Vec<StreamItem>, usize) {
    let flags = format!(r#""default_on":true,{extra}"#);
    let (guardrail, server) = bedrock_guardrail(
        "bedrock-stream",
        "post_call",
        &flags,
        BEDROCK_BLOCK_RESPONSE,
    )
    .await;
    let LiveGuardrail::Vendor(hook) = guardrail.as_ref() else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    let (input, input_rx) = mpsc::channel(4);
    let (output_tx, mut output) = mpsc::channel(4);
    for chunk in [FLAGGED_CHUNK, STOP_CHUNK] {
        let item = StreamItem::Json(serde_json::from_str(chunk).unwrap());
        input.send(item).await.unwrap();
    }
    drop(input);
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let stream = VendorStream {
        key: &key,
        data: &mut data,
        input: input_rx,
        output: output_tx,
    };
    let handed = match hook.streaming_iterator(stream).await {
        Ok(None) => Ok(true),
        Ok(Some(_remaining)) => Ok(false),
        Err(error) => Err(error),
    };
    let mut emitted = Vec::new();
    while let Some(sent) = output.recv().await {
        emitted.push(sent);
    }
    (handed, emitted, server.requests())
}

#[tokio::test]
async fn builtin_bedrock_refuses_a_flagged_buffered_stream() {
    let (handed, emitted, requests) = stream_through(r#""disable_exception_on_block":true,"#).await;
    assert!(handed.expect("the buffered stream is replaced with the block reply"));
    assert_eq!(requests, 1);
    assert_eq!(emitted.len(), 1);
    let Some(StreamItem::Json(GuardrailValue::Object(reply))) = emitted.first() else {
        panic!("the buffered stream is replaced with a chat chunk");
    };
    let Some(GuardrailValue::Array(choices)) = reply.get("choices") else {
        panic!("the block chunk has choices");
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        panic!("the block chunk has a choice");
    };
    let Some(GuardrailValue::Object(delta)) = choice.get("delta") else {
        panic!("the block choice has a delta");
    };
    assert_eq!(
        delta.get("content"),
        Some(&GuardrailValue::Text("blocked text".to_owned()))
    );
}

#[tokio::test]
async fn builtin_bedrock_raises_a_block_on_a_buffered_chat_stream() {
    let (handed, emitted, requests) = stream_through("").await;
    assert!(matches!(
        handed,
        Err(GuardrailFailure::HttpObject { status: 400, .. })
    ));
    assert_eq!(requests, 1);
    assert!(emitted.is_empty());
}

#[tokio::test]
async fn builtin_bedrock_scans_an_incremental_stream_through_the_unified_hook() {
    let (handed, emitted, requests) =
        stream_through(r#""streaming_buffer_until_moderated":false,"#).await;
    assert!(requests >= 1);
    assert!(handed.is_err() || !emitted.is_empty());
}

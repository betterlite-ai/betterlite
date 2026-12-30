use super::{BEDROCK_BLOCK_RESPONSE, bedrock_guardrail, bedrock_json, live};
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::VendorStream;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_BUFFER_RELEASE_ON_SCAN, STREAMING_BUFFER_UNTIL_MODERATED,
    STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE,
};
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

#[rstest::rstest]
#[case::unset("", (true, 5_u64, false, false))]
#[case::configured(
    r#""streaming_sampling_rate":3,"streaming_buffer_until_moderated":false,"streaming_end_of_stream_only":true,"#,
    (false, 3_u64, true, false)
)]
#[case::release_on_scan(
    r#""streaming_buffer_release_on_scan":true,"#,
    (true, 5_u64, false, true)
)]
#[tokio::test]
async fn streaming_attributes_answer_the_held_bedrock_stream_settings(
    #[case] extra: &str,
    #[case] expected: (bool, u64, bool, bool),
) {
    let (buffer_until_moderated, sampling_rate, end_of_stream_only, release_on_scan) = expected;
    let guardrail = live(
        "bedrock-attributes",
        &bedrock_json("post_call", extra, "http://127.0.0.1:1"),
    )
    .await;
    let LiveGuardrail::Vendor(hook) = guardrail.as_ref() else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    assert_eq!(
        hook.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_BUFFER_UNTIL_MODERATED.to_owned(),
                GuardrailValue::Boolean(buffer_until_moderated),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(sampling_rate),
            ),
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(end_of_stream_only),
            ),
            (
                STREAMING_BUFFER_RELEASE_ON_SCAN.to_owned(),
                GuardrailValue::Boolean(release_on_scan),
            ),
        ])
    );
}

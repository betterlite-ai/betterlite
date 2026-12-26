#![cfg(test)]

use betterlite_core::stream_log_assembly::gemini::Request;
use betterlite_models::decisions::Json;
use rstest::rstest;
use serde::Deserialize as _;
use serde_json::{from_str, json, to_value};

use super::transform;

const REQUEST: Request<'static> = Request {
    body: br#"{"responseId":"genai","candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5,"trafficType":"ON_DEMAND"}}"#,
    model: "requested",
    now: 1_735_689_600,
    legacy_functions: false,
};

#[rstest]
#[case::invalid_shape(br#"{"candidates":"private data"}"#)]
#[case::malformed(b"broken")]
fn logged_genai_invalid_body(#[case] body: &[u8]) {
    let error = transform(&Request { body, ..REQUEST }).unwrap_err();
    assert_eq!(error.to_string(), "Could not transform the GenAI response");
}

#[test]
fn logged_genai_response() {
    let value = to_value(transform(&REQUEST).unwrap()).unwrap();
    assert_eq!(value["created"], REQUEST.now);
    assert_eq!(value["id"], "genai");
    assert_eq!(value["model"], "requested");
    assert_eq!(value["choices"][0]["message"]["content"], "answer");
    assert_eq!(value["usage"]["total_tokens"], 5_i64);
    assert_eq!(
        value["_hidden_params"]["provider_specific_fields"]["traffic_type"],
        "ON_DEMAND"
    );
    assert_eq!(
        value["_hidden_params"]["vertex_ai_safety_results"],
        json!([])
    );
    assert!(value.get("service_tier").is_none());
}

#[test]
fn logged_genai_details_and_choices() {
    let value = to_value(transform(&REQUEST).unwrap()).unwrap();
    let choice = &value["choices"][0];
    assert!(choice.get("logprobs").is_none());
    assert_eq!(
        choice["provider_specific_fields"]["native_finish_reason"],
        "STOP"
    );
    assert_eq!(choice["message"].get("tool_calls"), Some(&json!(null)));
    assert!(choice["message"].get("audio").is_none());
    assert_eq!(
        Json::deserialize(&value["usage"]["completion_tokens_details"]).unwrap(),
        from_str::<Json>(r#"{"text_tokens":3}"#).unwrap()
    );
    assert_eq!(
        Json::deserialize(&value["usage"]["prompt_tokens_details"]).unwrap(),
        from_str::<Json>(
            r#"{
                "audio_tokens":null,"cached_tokens":null,"image_tokens":null,
                "text_tokens":null,"video_tokens":null
            }"#
        )
        .unwrap()
    );
}

#[test]
fn logged_genai_cached_prompt() {
    let request = Request {
        body: br#"{"usageMetadata":{"promptTokenCount":4,"cachedContentTokenCount":2,"totalTokenCount":4}}"#,
        ..REQUEST
    };
    let value = to_value(transform(&request).unwrap()).unwrap();
    assert_eq!(value["usage"]["cache_read_input_tokens"], 2_i64);
    assert_eq!(
        value["usage"]["prompt_tokens_details"]["cached_tokens"],
        2_i64
    );
}

#[test]
fn logged_genai_blocked_prompt() {
    let request = Request {
        body: br#"{"promptFeedback":{"blockReason":"SAFETY"},"usageMetadata":{"promptTokenCount":4,"totalTokenCount":4}}"#,
        ..REQUEST
    };
    let value = to_value(transform(&request).unwrap()).unwrap();
    assert_eq!(
        Json::deserialize(&value["usage"]).unwrap(),
        from_str::<Json>(
            r#"{
                "prompt_tokens":4, "completion_tokens":0, "total_tokens":4,
                "prompt_tokens_details":null, "completion_tokens_details":null
            }"#
        )
        .unwrap()
    );
}

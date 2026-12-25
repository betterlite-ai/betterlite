#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_translation::{BaseTranslation, TranslationCall};

use super::{TranscriptionTranslation, TranscriptionTranslationError};
use crate::guardrails::unified_simple::tests::fake::{FakeGuardrail, Recorded, applied, calls_of};

type Adapter = TranscriptionTranslation;

fn body(json: &str) -> BTreeMap<String, GuardrailValue> {
    serde_json::from_str(json).unwrap()
}

fn value(json: &str) -> GuardrailValue {
    serde_json::from_str(json).unwrap()
}

fn call<'request>(
    request_data: &'request mut BTreeMap<String, GuardrailValue>,
    logging_obj: Option<&'request mut GuardrailLogTarget>,
) -> TranslationCall<'request, GuardrailLogTarget> {
    TranslationCall {
        user_api_key_dict: None,
        request_data: Some(request_data),
        logging_obj,
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: false,
    }
}

fn refusal() -> GuardrailFailure {
    GuardrailFailure::Http {
        status: 400,
        detail: "blocked".to_owned(),
    }
}

fn is_refusal(error: &TranscriptionTranslationError) -> bool {
    matches!(
        error,
        TranscriptionTranslationError::Guardrail(GuardrailFailure::Http { status: 400, detail })
            if detail == "blocked"
    )
}

#[tokio::test]
async fn adapter_input_leaves_the_request_unchanged_without_a_guardrail_call() {
    let fake = FakeGuardrail::replying(&["safe"]);
    let calls = fake.calls();
    let original = body(r#"{"file": "audio.mp3", "model": "whisper-1"}"#);
    let mut data = original.clone();
    Adapter::default()
        .process_input_messages(&mut data, &applied(&fake), None)
        .await
        .unwrap();
    assert!(calls_of(&calls).is_empty());
    assert_eq!(data, original);
}

#[tokio::test]
async fn adapter_output_text_is_scanned_and_rewritten() {
    let fake = FakeGuardrail::replying(&["safe-transcript"]);
    let calls = fake.calls();
    let mut log_target = GuardrailLogTarget::default();
    let response = value(r#"{"text": "raw transcript", "model": "whisper-1"}"#);
    let mut request_data = BTreeMap::new();
    let rewritten = Adapter::default()
        .process_output_response(
            response.clone(),
            &applied(&fake),
            call(&mut request_data, Some(&mut log_target)),
        )
        .await
        .unwrap();
    let recorded: Vec<Recorded> = calls_of(&calls);
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].logged);
    assert_eq!(
        recorded[0].inputs.texts,
        Some(vec!["raw transcript".to_owned()])
    );
    assert_eq!(recorded[0].inputs.model, Some("whisper-1".to_owned()));
    assert_eq!(recorded[0].input_type, GuardrailInputType::Response);
    assert_eq!(
        rewritten,
        value(r#"{"text": "safe-transcript", "model": "whisper-1"}"#)
    );
    assert_eq!(request_data.get("response"), Some(&response));
}

#[tokio::test]
async fn adapter_output_forwards_the_user_key_metadata() {
    let fake = FakeGuardrail::replying(&["safe-transcript"]);
    let calls = fake.calls();
    let user_key = body(r#"{"user_id": "u1"}"#);
    let mut request_data = BTreeMap::new();
    let output_call = TranslationCall {
        user_api_key_dict: Some(&user_key),
        request_data: Some(&mut request_data),
        logging_obj: None,
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: false,
    };
    let response = value(r#"{"text": "raw transcript"}"#);
    Adapter::default()
        .process_output_response(response, &applied(&fake), output_call)
        .await
        .unwrap();
    assert_eq!(
        calls_of(&calls)[0].request_data.get("litellm_metadata"),
        Some(&value(r#"{"user_api_key_user_id": "u1"}"#))
    );
}

#[tokio::test]
async fn adapter_output_missing_text_makes_no_guardrail_call() {
    let fake = FakeGuardrail::replying(&["safe"]);
    let calls = fake.calls();
    let response = value(r#"{"model": "whisper-1"}"#);
    let mut request_data = BTreeMap::new();
    let returned = Adapter::default()
        .process_output_response(
            response.clone(),
            &applied(&fake),
            call(&mut request_data, None),
        )
        .await
        .unwrap();
    assert!(calls_of(&calls).is_empty());
    assert_eq!(returned, response);
    assert!(request_data.is_empty());
}

#[tokio::test]
async fn adapter_output_failure_is_returned() {
    let fake = FakeGuardrail::failing(refusal());
    let calls = fake.calls();
    let response = value(r#"{"text": "raw transcript"}"#);
    let mut request_data = BTreeMap::new();
    let error = Adapter::default()
        .process_output_response(response, &applied(&fake), call(&mut request_data, None))
        .await
        .unwrap_err();
    assert!(is_refusal(&error));
    assert_eq!(calls_of(&calls).len(), 1);
}

#[tokio::test]
async fn defaults_stream_methods_flags_and_hooks_keep_the_trait_values() {
    let fake = FakeGuardrail::replying(&["safe"]);
    let calls = fake.calls();
    let mut responses = vec![StreamItem::Json(value(r#"{"text": "raw transcript"}"#))];
    let original = responses.clone();
    Adapter::default()
        .process_streaming_response(
            &mut responses,
            &applied(&fake),
            call(&mut BTreeMap::new(), None),
        )
        .await
        .unwrap();
    assert_eq!(responses, original);
    assert_eq!(Adapter::default().get_streaming_scan_key(&responses), None);
    let failure = TranscriptionTranslationError::Guardrail(refusal());
    let chunks = Adapter::default().build_block_sse_chunks(&failure, true, Some(&responses));
    let items = Adapter::default().build_stream_error_items(&failure, Some(&responses));
    assert_eq!(chunks, None);
    assert_eq!(items, None);
    let tool_calls = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    assert_eq!(
        Adapter::default().get_structured_messages(&BTreeMap::new(), &tool_calls),
        None
    );
    assert!(
        Adapter::default()
            .extract_request_tool_names(&BTreeMap::new())
            .is_empty()
    );
    let response = value(r#"{"text": "raw transcript"}"#);
    assert_eq!(
        Adapter::default().post_call_hook_response(response.clone()),
        response
    );
    const {
        assert!(!<Adapter as BaseTranslation>::DELIVERS_ENDED_STREAM_REWRITES);
        assert!(!<Adapter as BaseTranslation>::ASSEMBLES_STREAMED_RESPONSE);
    }
    assert!(calls_of(&calls).is_empty());
}

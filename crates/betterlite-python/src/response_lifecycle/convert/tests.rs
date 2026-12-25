#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::api::response_id_codecs::response::build_response_id;
use betterlite_core::api::responses_compact_call::error::CompactResponsesError;
use betterlite_core::api::responses_lifecycle_call::error::{LifecycleError, LifecycleFailure};
use betterlite_core::api::responses_lifecycle_call::input::LifecycleTimeout;
use betterlite_core::api::responses_lifecycle_write::call::LifecycleOperation;
use betterlite_core::api::responses_lifecycle_write::error::{
    LifecycleWriteError, ResponsesLifecycleWriteError,
};
use betterlite_models::decisions::Json;
use betterlite_openai::response_input::{ResponsesInput, ResponsesItem};
use betterlite_openai::response_resources::request::InputItemsOrder;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use super::super::error::Failure;
use super::{
    ConvertError, compact_call, decoded_provider, hidden_params, read_input_items, read_retrieve,
    write_call,
};

fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()
}

#[test]
fn request_retrieve_reads_the_identity_and_the_extras() {
    let call = read_retrieve(
        r#"{"response_id":"resp_1","custom_llm_provider":"openai","api_key":"sk-test","api_base":"http://127.0.0.1:1/v1","extra_headers":{"X-Test":"1"},"extra_body":{"store":true},"extra_query":{"view":"full"},"timeout":2.5}"#,
    )
    .unwrap();
    assert_eq!(call.identity.response_id, "resp_1");
    assert_eq!(call.identity.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(
        call.identity.api_base.as_deref(),
        Some("http://127.0.0.1:1/v1")
    );
    assert!(call.identity.api_key.is_some());
    assert!(call.identity.timeout.as_ref().is_some_and(matches_seconds));
    assert_eq!(
        call.identity
            .extra_headers
            .as_ref()
            .and_then(|headers| headers.get("X-Test")),
        Some(&String::from("1"))
    );
    assert_eq!(
        call.extra_body.as_ref().and_then(|body| body.get("store")),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        call.extra_query
            .as_ref()
            .and_then(|query| query.get("view")),
        Some(&Json::Text(String::from("full")))
    );
}

const fn matches_seconds(timeout: &LifecycleTimeout) -> bool {
    matches!(timeout, LifecycleTimeout::Seconds(_))
}

#[test]
fn request_input_items_keep_an_explicit_null_limit() {
    let call = read_input_items(
        r#"{"response_id":"resp_1","after":"a","before":"b","include":["message"],"limit":null,"order":"asc"}"#,
    )
    .unwrap();
    assert_eq!(call.after.as_deref(), Some("a"));
    assert_eq!(call.before.as_deref(), Some("b"));
    assert_eq!(call.include, Some(vec![String::from("message")]));
    assert_eq!(call.limit, Some(None));
    assert_eq!(call.order, Some(Some(InputItemsOrder::Asc)));
}

#[test]
fn request_input_items_take_the_arguments_the_caller_sent() {
    let call = read_input_items(r#"{"response_id":"resp_1","limit":3,"order":"desc"}"#).unwrap();
    assert_eq!(call.limit, Some(Some(3)));
    assert_eq!(call.order, Some(Some(InputItemsOrder::Desc)));
}

#[test]
fn request_write_nests_the_litellm_params() {
    let call = write_call(
        r#"{"operation":"delete","response_id":"resp_1","custom_llm_provider":"openai","extra_body":{"x":1},"timeout":3.5,"params":{"api_base":"http://127.0.0.1:1/v1","api_key":"sk-test","ssl_verify":false,"metadata":{"user_id":"u1"}}}"#,
    )
    .unwrap();
    assert_eq!(call.operation, LifecycleOperation::Delete);
    assert_eq!(call.response_id, "resp_1");
    assert_eq!(call.timeout, Some(3.5_f64));
    assert_eq!(
        call.params.api_base.as_deref(),
        Some("http://127.0.0.1:1/v1")
    );
    assert!(call.params.api_key.is_some());
    assert_eq!(call.params.ssl_verify, Some(false));
    assert!(call.params.metadata.is_some());
    assert!(call.adelete_responses.is_none());
}

#[test]
fn request_write_refuses_an_unknown_top_level_field() {
    let error =
        write_call(r#"{"operation":"cancel","response_id":"resp_1","bogus":1}"#).unwrap_err();
    assert!(error.to_string().contains("bogus"));
}

#[test]
fn request_compact_moves_the_optional_params_into_the_kwargs() {
    let call = compact_call(
        r#"{"model":"gpt-4o","input":"hi","instructions":"short","previous_response_id":"resp_0","custom_llm_provider":"openai","api_key":"sk-test","api_base":"http://127.0.0.1:1/v1","ssl_verify":true,"timeout":4.0,"temperature":0.2,"extra_body":{"trace":true}}"#,
    )
    .unwrap();
    assert_eq!(call.model, "gpt-4o");
    assert_eq!(call.input, ResponsesInput::Text(String::from("hi")));
    assert_eq!(call.instructions.as_deref(), Some("short"));
    assert_eq!(call.previous_response_id.as_deref(), Some("resp_0"));
    assert_eq!(call.api_base.as_deref(), Some("http://127.0.0.1:1/v1"));
    assert!(call.api_key.is_some());
    assert_eq!(call.ssl_verify, Some(true));
    assert_eq!(call.timeout, Some(4.0_f64));
    assert!(matches!(
        call.kwargs.get("temperature"),
        Some(Json::Number(_))
    ));
    assert_eq!(
        call.extra_body.as_ref().and_then(|body| body.get("trace")),
        Some(&PromptJson::Bool(true))
    );
}

#[test]
fn request_compact_keeps_an_unread_flag_for_the_handler() {
    let call =
        compact_call(r#"{"model":"gpt-4o","input":["item"],"acompact_responses":true}"#).unwrap();
    assert_eq!(
        call.input,
        ResponsesInput::Items(vec![ResponsesItem(PromptJson::Text(String::from("item")))])
    );
    assert_eq!(call.acompact_responses, Some(Json::Bool(true)));
}

#[test]
fn request_decoded_provider_prefers_the_encoded_id() {
    let encoded = build_response_id(Some("openai"), Some("m1"), "resp_1");
    assert_eq!(decoded_provider(&encoded, Some("azure")), "openai");
}

#[test]
fn request_decoded_provider_falls_back_to_the_argument() {
    assert_eq!(decoded_provider("resp_1", Some("openai")), "openai");
    assert_eq!(
        decoded_provider(
            "resp_bGl0ZWxsbTpjdXN0b21fbGxtX3Byb3ZpZGVyOjttb2RlbF9pZDpOb25lO3Jlc3BvbnNlX2lkOnJlc3BfOQ==",
            Some("openai")
        ),
        "openai"
    );
    assert_eq!(decoded_provider("resp_1", None), "");
}

#[test]
fn request_hidden_params_name_the_provider() {
    assert_eq!(
        hidden_params("openai"),
        BTreeMap::from([(String::from("custom_llm_provider"), String::from("openai"))])
    );
    assert!(hidden_params("").is_empty());
}

#[test]
fn error_read_missing_provider_is_a_connection_error() {
    let redactor = redactor();
    let failure = LifecycleFailure::new(LifecycleError::MissingProvider, None, &redactor);
    let payload = Failure::Read {
        failure: Box::new(failure),
        provider: String::new(),
    }
    .payload(&redactor);
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(payload.status_code, Some(500));
    assert_eq!(payload.llm_provider, None);
}

#[test]
fn error_write_refusal_is_a_connection_error() {
    let redactor = redactor();
    let failure = ResponsesLifecycleWriteError {
        error: LifecycleWriteError::MissingProvider,
        provider: String::new(),
    };
    let payload = Failure::Write(Box::new(failure)).payload(&redactor);
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(payload.status_code, Some(500));
    assert_eq!(payload.llm_provider, None);
    assert!(payload.message.contains("custom_llm_provider"));
}

#[test]
fn error_compact_missing_provider_is_a_connection_error() {
    let redactor = redactor();
    let payload = Failure::Compact {
        error: Box::new(CompactResponsesError::MissingProvider),
        provider: String::new(),
        model: String::from("gpt-4o"),
    }
    .payload(&redactor);
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(payload.status_code, Some(500));
    assert_eq!(payload.llm_provider, None);
    assert_eq!(payload.model.as_deref(), Some("gpt-4o"));
}

#[test]
fn error_conversion_refusal_is_a_value_error() {
    let redactor = redactor();
    let source = serde_json::from_str::<Json>("{").unwrap_err();
    let payload = Failure::Convert(ConvertError::Json { source }).payload(&redactor);
    assert_eq!(payload.kind, "ValueError");
    assert_eq!(payload.status_code, Some(400));
    assert_eq!(payload.llm_provider, None);
    assert_eq!(payload.model, None);
}

#[test]
fn error_payload_carries_the_native_keys() {
    let redactor = redactor();
    let failure = LifecycleFailure::new(LifecycleError::MissingProvider, None, &redactor);
    let payload = Failure::Read {
        failure: Box::new(failure),
        provider: String::from("openai"),
    }
    .payload(&redactor);
    let encoded = serde_json::to_string(&payload).unwrap();
    assert!(encoded.contains("\"type\":\"APIConnectionError\""));
    assert!(encoded.contains("custom_llm_provider is required but passed as None"));
    assert!(encoded.contains("\"status_code\":500"));
    assert!(encoded.contains("\"llm_provider\":\"openai\""));
}

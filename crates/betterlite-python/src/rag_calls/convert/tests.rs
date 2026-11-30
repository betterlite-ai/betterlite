#![cfg(test)]

use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_error::envelope::WireField;
use betterlite_error::error::details::{ResponseDetails, ResponseStatus};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::params::SearchParams;
use betterlite_sdk::rag_query_call::pipeline::SearchStepCall;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;
use std::collections::BTreeMap;

use crate::completion::setup::ModuleCredentials as _;
use crate::rag_calls::convert::EmbeddingSettingsWire;
use crate::rerank::convert::RerankSettingsWire;
use crate::vector_search::RagSearcher;

use super::*;

const INGEST: &str = r#"{
    "entry": "ingest",
    "credentials": [
        {"credential_name": "openai-creds", "credential_values": {"api_key": "sk-1"}}
    ],
    "embedding": {
        "api_base": "http://127.0.0.1:1/v1", "api_key": "sk-2",
        "openai_key": "sk-5", "drop_params": true
    }
}"#;

const QUERY: &str = r#"{
    "entry": "query",
    "completion_session": {},
    "completion_settings": {"drop_params": true},
    "vector_store": {"api_key": "sk-3"},
    "rerank": {"api_key": "sk-4"},
    "cost": {"model_cost": {}}
}"#;

const SEARCH_FIELDS: &str = r#"{
    "filters": {"kind": "doc"},
    "extra_headers": {"x-tenant": "a"},
    "extra_body": {"truncate": true},
    "timeout": 2.5,
    "region": "us-east-1"
}"#;

#[test]
fn request_session_wire_reads_the_ingest_entry_and_its_credential() {
    let wire: SessionWire = serde_json::from_str(INGEST).unwrap();
    assert_eq!(wire.entry, Entry::Ingest);
    assert_eq!(wire.credentials.len(), 1);
    assert_eq!(wire.credentials[0].credential_name, "openai-creds");
    assert!(
        wire.credentials[0]
            .credential_values
            .0
            .contains_key("api_key")
    );
    assert!(wire.completion_session.is_none());
    let embedding = wire.embedding;
    assert_eq!(embedding.api_base.as_deref(), Some("http://127.0.0.1:1/v1"));
    assert_eq!(
        embedding
            .openai_key
            .as_ref()
            .map(secrecy::ExposeSecret::expose_secret),
        Some("sk-5")
    );
    assert_eq!(embedding.drop_params, Some(true));
}

#[test]
fn request_session_wire_reads_the_query_entry_and_its_sub_wires() {
    let wire: SessionWire = serde_json::from_str(QUERY).unwrap();
    assert_eq!(wire.entry, Entry::Query);
    assert_eq!(
        wire.completion_settings.unwrap().get("drop_params"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        wire.vector_store.unwrap().get("api_key"),
        Some(&Json::Text(String::from("sk-3")))
    );
    assert!(wire.rerank.is_some());
    assert!(wire.cost.is_some());
}

#[test]
fn request_session_wire_refuses_an_unknown_entry() {
    let error = serde_json::from_str::<SessionWire>(r#"{"entry": "search"}"#).unwrap_err();
    assert!(error.to_string().contains("unknown variant"));
}

#[test]
fn request_ingest_wire_reads_the_options_and_the_file_dict() {
    let text = r#"{
        "ingest_options": {
            "name": "docs",
            "chunking_strategy": {"type": "auto"},
            "vector_store": {"custom_llm_provider": "openai", "vector_store_id": "vs-1"}
        },
        "file": {"filename": "doc.txt", "content": "aGVsbG8=", "content_type": "text/plain"}
    }"#;
    let wire: IngestWire = serde_json::from_str(text).unwrap();
    assert_eq!(wire.ingest_options.name.as_deref(), Some("docs"));
    assert_eq!(wire.file.unwrap().filename.as_deref(), Some("doc.txt"));
    assert!(wire.file_data.is_none());
    assert!(wire.file_url.is_none());
}

#[test]
fn request_ingest_wire_refuses_a_key_ingest_options_does_not_take() {
    let text = r#"{"ingest_options": {"checksum": "abc"}}"#;
    let error = serde_json::from_str::<IngestWire>(text).unwrap_err();
    assert!(error.to_string().contains("unknown field"));
}

#[test]
fn request_file_data_resolves_the_base64_content() {
    let wire = FileDataWire {
        filename: String::from("doc.txt"),
        content: String::from("aGVsbG8="),
        content_type: String::from("text/plain"),
    };
    let resolved = wire.resolve().unwrap();
    assert_eq!(resolved.filename, "doc.txt");
    assert_eq!(resolved.content, b"hello");
    assert_eq!(resolved.content_type, "text/plain");
}

#[test]
fn request_file_data_refuses_content_that_is_not_base64() {
    let wire = FileDataWire {
        filename: String::from("doc.txt"),
        content: String::from("not base64!"),
        content_type: String::from("text/plain"),
    };
    let failure = wire.resolve().unwrap_err();
    assert!(failure.to_string().contains("base64"));
}

#[test]
fn request_query_wire_defaults_the_stream_and_the_rerank() {
    let text = r#"{
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "who wrote this"}],
        "retrieval_config": {"vector_store_id": "vs-1"},
        "extras": {"api_base": "http://127.0.0.1:1"}
    }"#;
    let wire: QueryWire = serde_json::from_str(text).unwrap();
    assert!(!wire.stream);
    assert!(wire.rerank.is_none());
    assert!(wire.vector_store_params.is_none());
    assert_eq!(
        wire.extras.get("api_base"),
        Some(&Json::Text(String::from("http://127.0.0.1:1")))
    );
}

#[test]
fn request_query_wire_carries_a_non_list_messages_as_given() {
    // the pipeline, not this wire, refuses a messages that is not a list, naming the field
    let text = r#"{"model": "gpt-4o", "messages": "hi", "retrieval_config": {}}"#;
    let wire: QueryWire = serde_json::from_str(text).unwrap();
    assert_eq!(wire.messages, Json::Text(String::from("hi")));
}

#[test]
fn request_rerank_settings_read_all_seven_module_keys() {
    let text = r#"{
        "api_base": "http://127.0.0.1:1",
        "api_key": "sk-1",
        "cohere_key": "sk-2",
        "drop_params": true,
        "headers": {"x-tenant": "a"},
        "infinity_key": "sk-3",
        "togetherai_api_key": "sk-4"
    }"#;
    let settings: RerankSettingsWire = serde_json::from_str(text).unwrap();
    assert_eq!(settings.api_base.as_deref(), Some("http://127.0.0.1:1"));
    assert!(settings.api_key.is_some());
    assert!(settings.cohere_key.is_some());
    assert_eq!(settings.drop_params, Some(true));
    assert!(settings.headers.is_some());
    assert!(settings.infinity_key.is_some());
    assert!(settings.togetherai_api_key.is_some());
    let session: SessionWire =
        serde_json::from_str(&format!(r#"{{"entry": "query", "rerank": {text}}}"#)).unwrap();
    assert!(session.rerank.is_some());
}

#[test]
fn request_embedding_settings_fall_back_to_the_openai_key() {
    let wire: EmbeddingSettingsWire =
        serde_json::from_str(r#"{"api_key": "", "openai_key": "sk-openai", "drop_params": true}"#)
            .unwrap();
    assert_eq!(
        wire.api_key().map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-openai"))
    );
    assert_eq!(wire.api_base(), None);
    assert_eq!(wire.drop_params, Some(true));
}

#[test]
fn request_search_wire_keeps_the_http_extras_out_of_the_provider_params() {
    let fields: Params = serde_json::from_str(SEARCH_FIELDS).unwrap();
    let params = SearchParams { fields };
    let call = SearchStepCall {
        vector_store_id: "vs-1",
        query: "who wrote this",
        max_num_results: Some(3),
        custom_llm_provider: Some("openai"),
        params: &params,
    };
    let wire = RagSearcher::wire(&call).unwrap();
    assert_eq!(
        wire.extra_headers,
        Some(BTreeMap::from([(
            String::from("x-tenant"),
            String::from("a")
        )]))
    );
    assert_eq!(
        wire.extra_body
            .as_ref()
            .and_then(|body| body.get("truncate")),
        Some(&Json::Bool(true))
    );
    assert_eq!(wire.timeout, Some(2.5_f64));
    assert_eq!(
        wire.optional.get("max_num_results"),
        Some(&Json::Number(Number::from(3_i64)))
    );
    assert!(wire.optional.contains_key("filters"));
    assert_eq!(
        wire.kwargs.get("region"),
        Some(&Json::Text(String::from("us-east-1")))
    );
    assert!(!wire.kwargs.contains_key("extra_headers"));
    assert!(!wire.kwargs.contains_key("extra_body"));
    assert!(!wire.kwargs.contains_key("timeout"));
}

#[rstest]
#[case::extra_headers("extra_headers", Json::Text(String::from("nope")))]
#[case::extra_body("extra_body", Json::List(Vec::new()))]
#[case::timeout("timeout", Json::Text(String::from("soon")))]
fn request_search_wire_refuses_an_extra_it_cannot_read_as_its_type(
    #[case] name: &str,
    #[case] value: Json,
) {
    let fields = Params::from([(String::from(name), value)]);
    let params = SearchParams { fields };
    let call = SearchStepCall {
        vector_store_id: "vs-1",
        query: "who wrote this",
        max_num_results: None,
        custom_llm_provider: Some("openai"),
        params: &params,
    };
    let error = RagSearcher::wire(&call).unwrap_err();
    let metadata = error.metadata();
    assert_eq!(metadata.status_code, 400_u16);
    assert_eq!(metadata.param, WireField::Text(String::from(name)));
    assert_eq!(metadata.provider.as_deref(), Some("openai"));
    assert_eq!(metadata.model, None);
    assert!(class_message(&error).contains(name));
}

#[test]
fn request_search_wire_takes_a_null_extra_as_unset() {
    let fields: Params =
        serde_json::from_str(r#"{"extra_headers": null, "extra_body": null, "timeout": null}"#)
            .unwrap();
    let params = SearchParams { fields };
    let call = SearchStepCall {
        vector_store_id: "vs-1",
        query: "who wrote this",
        max_num_results: None,
        custom_llm_provider: Some("openai"),
        params: &params,
    };
    let wire = RagSearcher::wire(&call).unwrap();
    assert_eq!(wire.extra_headers, None);
    assert_eq!(wire.extra_body, None);
    assert_eq!(wire.timeout, None);
}

fn bad_request() -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails {
        message: String::from("the store refused the query"),
        model: Some(String::from("gpt-4o")),
        provider: Some(String::from("openai")),
        max_retries: Some(2),
        num_retries: Some(1),
        body_type: None,
        body_param: None,
        body_code: None,
        status: ResponseStatus::default(),
    }))
}

#[test]
fn error_payload_names_the_class_and_keeps_the_status() {
    let payload = NativeRagErrorPayload::from_class(&bad_request());
    assert_eq!(payload.kind, "BadRequestError");
    assert_eq!(payload.message, "the store refused the query");
    assert_eq!(payload.status_code, Some(400));
    assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
    assert_eq!(payload.model.as_deref(), Some("gpt-4o"));
    assert_eq!(payload.num_retries, Some(1));
    assert_eq!(payload.max_retries, Some(2));
}

#[test]
fn error_payload_of_a_plain_exception_carries_no_status() {
    let payload = NativeRagErrorPayload::from_class(&plain_error("No query found in messages"));
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.status_code, None);
    assert_eq!(payload.message, "No query found in messages");
}

#[test]
fn error_payload_serializes_the_type_field() {
    let payload = NativeRagErrorPayload::from_class(&bad_request());
    let text = serde_json::to_string(&payload).unwrap();
    assert!(text.contains(r#""type":"BadRequestError""#));
}

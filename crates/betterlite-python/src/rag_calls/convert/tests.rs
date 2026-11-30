#![cfg(test)]

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{ResponseDetails, ResponseStatus};
use betterlite_sdk::call_wrapper::error::plain_error;

use super::*;

const INGEST: &str = r#"{
    "entry": "ingest",
    "credentials": [
        {"credential_name": "openai-creds", "credential_info": {}, "credential_values": {"api_key": "sk-1"}}
    ],
    "embedding": {"api_base": "http://127.0.0.1:1/v1", "api_key": "sk-2"}
}"#;

const QUERY: &str = r#"{
    "entry": "query",
    "completion_session": {},
    "completion_settings": {"drop_params": true},
    "vector_store": {"api_key": "sk-3"},
    "rerank": {"api_key": "sk-4"},
    "cost": {"model_cost": {}}
}"#;

#[test]
fn request_session_wire_reads_the_ingest_entry_and_its_credential() {
    let wire: SessionWire = serde_json::from_str(INGEST).unwrap();
    assert_eq!(wire.entry, Entry::Ingest);
    assert_eq!(wire.credentials.len(), 1);
    assert_eq!(wire.credentials[0].credential_name, "openai-creds");
    assert!(wire.completion_session.is_none());
    assert_eq!(
        wire.embedding.and_then(|embedding| embedding.api_base),
        Some(String::from("http://127.0.0.1:1/v1"))
    );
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
fn request_query_wire_refuses_messages_of_the_wrong_shape() {
    let text = r#"{"model": "gpt-4o", "messages": "hi", "retrieval_config": {}}"#;
    let failure = serde_json::from_str::<QueryWire>(text).unwrap_err();
    assert!(failure.to_string().contains("expected"));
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
    assert_eq!(payload.kind, "APIError");
    assert_eq!(payload.status_code, None);
    assert_eq!(payload.message, "No query found in messages");
}

#[test]
fn error_payload_serializes_the_type_field() {
    let payload = NativeRagErrorPayload::from_class(&bad_request());
    let text = serde_json::to_string(&payload).unwrap();
    assert!(text.contains(r#""type":"BadRequestError""#));
}

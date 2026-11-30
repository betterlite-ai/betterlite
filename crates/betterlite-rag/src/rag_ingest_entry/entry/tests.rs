#![cfg(test)]

use betterlite_config::rag::document::ingest::RAGIngestStatus;
use betterlite_core::rag::ingestion::config::IngestionOptions;
use betterlite_core::rag::ingestion::upload::FileData;
use betterlite_openai::api::speech_chat_bridge::audio_base64::SpeechAudioError;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};

use super::{FileObject, IngestCall, aingest, raised_ingest_error, resolve_file_data};
use crate::rag_ingest_entry::IngestError;
use crate::rag_ingest_entry::SetupError;
use crate::rag_ingest_entry::tests::support::{deps as test_deps, redactor};

fn object(text: &str) -> IngestionOptions {
    serde_json::from_str(text).expect("the ingest options")
}

fn openai_call(options: IngestionOptions) -> IngestCall {
    IngestCall {
        options,
        file_data: None,
        file: None,
        file_url: None,
        file_id: None,
        router: None,
    }
}

#[test]
fn file_object_defaults_fill_absent_keys() {
    let object = FileObject {
        filename: None,
        content: Some("aGVsbG8=".to_owned()),
        content_type: None,
    };
    let data = resolve_file_data(None, Some(object))
        .expect("the base64 file")
        .expect("a file");
    assert_eq!(data.filename, "document");
    assert_eq!(data.content, b"hello");
    assert_eq!(data.content_type, "application/octet-stream");
}

#[test]
fn file_object_keeps_the_values_it_gives() {
    let object = FileObject {
        filename: Some("notes.txt".to_owned()),
        content: Some("aGk=".to_owned()),
        content_type: Some("text/plain".to_owned()),
    };
    let data = resolve_file_data(None, Some(object))
        .expect("the base64 file")
        .expect("a file");
    assert_eq!(data.filename, "notes.txt");
    assert_eq!(data.content, b"hi");
    assert_eq!(data.content_type, "text/plain");
}

#[test]
fn file_object_is_ignored_when_file_data_is_given() {
    let given = FileData {
        filename: "direct.txt".to_owned(),
        content: b"direct".to_vec(),
        content_type: "text/plain".to_owned(),
    };
    let object = FileObject {
        filename: None,
        content: Some("aGVsbG8=".to_owned()),
        content_type: None,
    };
    let data = resolve_file_data(Some(given.clone()), Some(object))
        .expect("the given file data")
        .expect("a file");
    assert_eq!(data, given);
}

#[test]
fn file_object_bad_base64_is_a_binascii_error() {
    let object = FileObject {
        filename: None,
        content: Some("bad!".to_owned()),
        content_type: None,
    };
    let failure = resolve_file_data(None, Some(object)).expect_err("bad base64");
    assert_eq!(failure, SpeechAudioError::Padding);
}

#[test]
fn file_object_non_ascii_is_a_value_error() {
    let object = FileObject {
        filename: None,
        content: Some("\u{e9}".to_owned()),
        content_type: None,
    };
    let failure = resolve_file_data(None, Some(object)).expect_err("non-ascii");
    assert_eq!(failure, SpeechAudioError::NonAscii);
}

#[test]
fn file_object_empty_content_decodes_to_no_bytes() {
    let object = FileObject {
        filename: None,
        content: Some(String::new()),
        content_type: None,
    };
    let data = resolve_file_data(None, Some(object))
        .expect("empty base64")
        .expect("a file");
    assert!(data.content.is_empty());
}

#[test]
fn error_types_match_the_python_exception_names() {
    assert_eq!(
        IngestError::Setup(SetupError::ProviderValue).exception_type(),
        "ValueError"
    );
    assert_eq!(
        IngestError::File(SpeechAudioError::NonAscii).exception_type(),
        "ValueError"
    );
    assert_eq!(
        IngestError::File(SpeechAudioError::Padding).exception_type(),
        "Error"
    );
}

#[test]
fn mapped_error_names_the_litellm_class_of_a_setup_failure() {
    let raised = raised_ingest_error(
        IngestError::Setup(SetupError::ProviderValue),
        Some("openai"),
        &redactor(),
    );
    assert_eq!(class_name(&raised.class), "APIConnectionError");
    assert_eq!(class_status(&raised.class), Some(500));
    assert_eq!(
        raised.error.to_string(),
        "the vector_store.custom_llm_provider value must be a string"
    );
}

#[test]
fn mapped_error_names_the_litellm_class_of_a_file_failure() {
    let raised = raised_ingest_error(
        IngestError::File(SpeechAudioError::Padding),
        Some("openai"),
        &redactor(),
    );
    assert_eq!(class_name(&raised.class), "APIConnectionError");
    assert_eq!(class_status(&raised.class), Some(500));
    assert_eq!(raised.error.to_string(), "Incorrect padding");
}

#[tokio::test]
async fn mapped_error_without_a_provider_is_still_a_connection_error() {
    let deps = test_deps();
    let failure = aingest(
        openai_call(object(
            r#"{"vector_store":{"custom_llm_provider":"bogus"}}"#,
        )),
        &deps,
    )
    .await
    .expect_err("an unsupported provider");
    assert_eq!(class_name(&failure.class), "APIConnectionError");
    assert_eq!(class_status(&failure.class), Some(500));
}

#[tokio::test]
async fn mapped_error_with_no_vector_store_is_still_a_connection_error() {
    let deps = test_deps();
    let failure = aingest(openai_call(object("{}")), &deps)
        .await
        .expect_err("a request with no source");
    assert_eq!(class_name(&failure.class), "APIConnectionError");
    assert_eq!(class_status(&failure.class), Some(500));
    assert_eq!(
        failure.error.to_string(),
        "a file source is required: file_data, file_url, or file_id"
    );
}

#[tokio::test]
async fn aingest_returns_the_ids_the_openai_ports_report() {
    let deps = test_deps();
    let mut call = openai_call(object(
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    ));
    call.file_data = Some(FileData {
        filename: "notes.txt".to_owned(),
        content: b"hello".to_vec(),
        content_type: "text/plain".to_owned(),
    });
    let response = aingest(call, &deps).await.expect("the ingest completes");
    assert!(matches!(response.status, RAGIngestStatus::Completed));
    assert_eq!(response.vector_store_id.as_deref(), Some("vs-1"));
    assert_eq!(response.file_id.as_deref(), Some("file-1"));
    assert!(response.error.is_none());
}

#[tokio::test]
async fn aingest_fetches_a_file_url_and_ignores_an_empty_one() {
    let deps = test_deps();
    let mut call = openai_call(object(
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    ));
    call.file_url = Some("http://files.test/a.txt".to_owned());
    let response = aingest(call, &deps)
        .await
        .expect("the fetched file ingests");
    assert!(matches!(response.status, RAGIngestStatus::Completed));
    assert_eq!(response.vector_store_id.as_deref(), Some("vs-1"));
    assert_eq!(response.file_id.as_deref(), Some("file-1"));

    let mut blank = openai_call(object(
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    ));
    blank.file_url = Some(String::new());
    let failure = aingest(blank, &deps)
        .await
        .expect_err("a blank URL names no source");
    assert_eq!(
        failure.error.to_string(),
        "a file source is required: file_data, file_url, or file_id"
    );
}

#[tokio::test]
async fn aingest_uses_a_file_id_and_ignores_an_empty_one() {
    let deps = test_deps();
    let mut call = openai_call(object(
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    ));
    call.file_id = Some("file-existing".to_owned());
    let response = aingest(call, &deps)
        .await
        .expect("the existing file reaches the store");
    assert!(matches!(response.status, RAGIngestStatus::Failed));
    assert_eq!(
        response.error.as_deref(),
        Some("vector_store_id is required when ingesting an existing file_id")
    );

    let mut blank = openai_call(object(
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    ));
    blank.file_id = Some(String::new());
    let failure = aingest(blank, &deps)
        .await
        .expect_err("a blank id names no source");
    assert_eq!(
        failure.error.to_string(),
        "a file source is required: file_data, file_url, or file_id"
    );
}

#[tokio::test]
async fn aingest_maps_a_bad_base64_file_to_the_connection_error() {
    let deps = test_deps();
    let mut call = openai_call(object(
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    ));
    call.file = Some(FileObject {
        filename: None,
        content: Some("bad!".to_owned()),
        content_type: None,
    });
    let failure = aingest(call, &deps).await.expect_err("bad base64");
    assert_eq!(class_name(&failure.class), "APIConnectionError");
    assert_eq!(class_status(&failure.class), Some(500));
    assert_eq!(failure.error.to_string(), "Incorrect padding");
}

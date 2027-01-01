#![cfg(test)]

use std::future::ready;
use std::str;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_content_stream::target::ContentReply;
use betterlite_core::api::vertex_service_bindings::BatchProjection;
use betterlite_openai::files::records::{CreatePurpose, FileStatus};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_vertex::gemini_media::gcs_metadata::GcsDeps;
use betterlite_vertex::gemini_options::defaults::OptionSettings;
use betterlite_vertex::gemini_thinking::settings::{
    MinimalEffortSupport, ThinkingBudgets, ThinkingSettings,
};
use betterlite_vertex::model_policy::capabilities::{
    CapabilityKind, CapabilityLookupError, ModelCapabilityLookup,
};
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use betterlite_vertex::vertex_batch_download::streaming::FileContentStreamingResult;
use betterlite_vertex::vertex_batch_upload::rows::{RowContext, RowMappers as _};
use betterlite_vertex::vertex_files::FileRequest;
use betterlite_vertex::vertex_files::error::VertexFilesError;
use futures_util::{StreamExt as _, stream};
use http::Method;
use http::header::{CONTENT_LENGTH, HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::error::Category;
use uuid::Uuid;

use super::{VertexServicePrepared, deployment, support::Fixture};
use crate::operation::{OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use crate::vertex_service_dispatch::download::streamed;
use crate::vertex_service_dispatch::files::{
    BatchRows, FileOperation, PreparationError, file_headers, prepare_upload,
};
use crate::vertex_service_dispatch::native::{NativeError, ServiceOperation};
use crate::vertex_service_dispatch::{VertexServiceRequest, VertexServiceResult};

const METADATA: &str = r#"{"id":"docs/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;
const ID: &str = "gs://docs/litellm-vertex-files/f";
const DEADLINE: Duration = Duration::from_secs(8);

#[tokio::test]
async fn malformed_extra_headers_preserve_decode_category_without_revealing_token() {
    let fixture = Fixture::new(&[]);
    let mut entry = deployment("reader", "p");
    entry.storage.extra_headers = Some(SecretString::from(r#""Bearer private-test-token""#));
    let error = file_headers(
        &entry,
        &entry.storage.headers,
        None,
        fixture.services().credentials,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        NativeError::Setting("extra_headers", Some(Category::Data))
    ));
    assert_eq!(
        error.to_string(),
        "invalid type for Vertex deployment field extra_headers"
    );
    assert!(!format!("{error:?}").contains("private-test-token"));
    assert!(fixture.executor.loads().is_empty());
}

#[tokio::test]
async fn metadata_with_key_preserves_authorization_without_minting() {
    let fixture = Fixture::new(&[(200, METADATA)]);
    let mut entry = deployment("reader", "p");
    entry.storage.buckets.deployment = Some("docs".to_owned());
    entry.storage.api_key = Some(SecretString::from("provided"));
    entry
        .storage
        .headers
        .insert("Authorization".to_owned(), "Bearer provided".to_owned());
    entry
        .storage
        .headers
        .insert("x-goog-user-project".to_owned(), "billing".to_owned());
    let read = ServiceOperation::File(FileOperation::Metadata(ID), DEADLINE);
    fixture
        .services()
        .execute(
            &OperationRequest::VertexService(VertexServiceRequest),
            &PreparedRequest::VertexService(entry),
            read,
        )
        .await
        .unwrap();
    let seen = fixture.transport.seen();
    assert_eq!(seen[0].authorization, "Bearer provided");
    assert_eq!(seen[0].billing.as_deref(), Some("billing"));
    assert!(fixture.executor.loads().is_empty());
}

#[tokio::test]
async fn metadata_and_delete_use_only_the_prepared_bucket() {
    let fixture = Fixture::new(&[(200, METADATA), (204, "")]);
    let services = fixture.services();
    let mut entry = deployment("reader", "p");
    entry.storage.buckets.deployment = Some("docs".to_owned());
    let prepared = PreparedRequest::VertexService(entry);
    let request = OperationRequest::VertexService(VertexServiceRequest);
    let wrong = FileOperation::Metadata("gs://other/litellm-vertex-files/f");
    let refused = services
        .execute(&request, &prepared, ServiceOperation::File(wrong, DEADLINE))
        .await;
    assert!(matches!(
        refused,
        Err(NativeError::File(VertexFilesError::Gcs(_)))
    ));
    assert!(fixture.executor.loads().is_empty());
    let read = ServiceOperation::File(FileOperation::Metadata(ID), DEADLINE);
    let answer = services.execute(&request, &prepared, read).await.unwrap();
    let OperationResult::VertexService(VertexServiceResult::File(file)) = answer else {
        panic!("expected metadata");
    };
    assert_eq!(file.id, ID);
    assert_eq!(file.bytes, 42);
    assert_eq!(file.status, Some(FileStatus::Processed));
    let delete = ServiceOperation::File(FileOperation::Delete(ID), DEADLINE);
    let result = services.execute(&request, &prepared, delete).await.unwrap();
    let OperationResult::VertexService(VertexServiceResult::Deleted(receipt)) = result else {
        panic!("expected deletion");
    };
    assert!(receipt.deleted);
    assert_eq!(receipt.id, ID);
    check_metadata_calls(&fixture);
}

fn check_metadata_calls(fixture: &Fixture) {
    let calls = fixture.transport.seen();
    let [get, removal] = calls.as_slice() else {
        panic!("expected metadata followed by deletion");
    };
    assert_eq!(get.method, Method::GET);
    assert_eq!(removal.method, Method::DELETE);
    assert_eq!(
        get.url,
        "https://storage.googleapis.com/storage/v1/b/docs/o/litellm-vertex-files%2Ff"
    );
    assert_eq!(removal.url, get.url);
    assert_eq!(get.authorization, "Bearer tok-reader");
    assert_eq!(removal.authorization, get.authorization);
    assert!(get.sensitive);
    assert!(removal.sensitive);
}

struct TextModel;
impl ModelCapabilityLookup for TextModel {
    fn supports(
        &self,
        _kind: CapabilityKind,
        _model: &str,
        _provider: &str,
    ) -> Result<bool, CapabilityLookupError> {
        Ok(true)
    }
}
impl MinimalEffortSupport for TextModel {
    fn disables_minimal(&self, _model: &str) -> bool {
        false
    }
}
impl RemoteMediaFetcher for TextModel {
    fn convert_url(
        &self,
        url: &str,
    ) -> impl Future<Output = Result<String, ImageFetchError>> + Send {
        ready(Err(ImageFetchError::Attempts {
            url: url.to_owned(),
        }))
    }
    fn convert_urls(
        &self,
        urls: &[String],
    ) -> impl Future<Output = Result<Vec<String>, ImageFetchError>> + Send {
        ready(Err(ImageFetchError::Attempts {
            url: urls.join(","),
        }))
    }
}

const ORIGINAL: &str = concat!(
    r#"{"custom_id":"x","method":"POST","url":"/v1/responses","body":{"model":"gemini-2.5-flash","input":"Explain"}}"#,
    "\n",
    r#"{"custom_id":"y","method":"POST","url":"/v1/chat/completions","body":{"model":"gemini-2.5-flash","messages":[{"role":"developer","content":"Concise"},{"role":"user","content":"Hi"}]}}"#
);
const THINKING: ThinkingSettings = ThinkingSettings {
    budgets: ThinkingBudgets {
        minimal: 128,
        minimal_flash: 1,
        minimal_pro: 128,
        minimal_flash_lite: 1,
        low: 1024,
        medium: 2048,
        high: 4096,
        disable: 0,
    },
    default_thinking_level_low: false,
};

fn upload_rows<'call>(
    fixture: &'call Fixture,
    cache: &'call DualLocalCache,
    limits: ApiLimits,
) -> BatchRows<'call> {
    let projection = BatchProjection { limits, cache };
    let rows = BatchRows {
        projection,
        gcs: Some(GcsDeps {
            transport: &fixture.transport,
            tokens: fixture.services().credentials,
        }),
    };
    assert!(rows.gcs_deps().is_some());
    rows
}

async fn prepare_jsonl<'call>(
    fixture: &Fixture,
    entry: &'call VertexServicePrepared,
    limits: ApiLimits,
    passthrough: bool,
) -> Result<FileOperation<'call>, PreparationError> {
    let cache = &DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap();
    let rows = upload_rows(fixture, cache, limits);
    let context = RowContext {
        mappers: &rows,
        fetcher: &TextModel,
        capabilities: &TextModel,
        options: &OptionSettings::default(),
        schema: &Settings::default(),
        thinking: &THINKING,
        support: &TextModel,
        modify_params: true,
    };
    let file = FileData::Tuple3 {
        filename: Some("batch.jsonl".to_owned()),
        content: FileBody::Bytes(ORIGINAL.as_bytes().to_vec()),
        content_type: Some("application/jsonl".to_owned()),
    };
    let input = FileRequest {
        file: &file,
        purpose: CreatePurpose::Batch,
        deployment_model: Some("vertex_ai/gemini-2.5-flash"),
        passthrough,
        custom_endpoint: false,
    };
    prepare_upload(input, entry, Uuid::nil(), &context).await
}

#[tokio::test]
async fn upload_rejects_another_deployment_before_loading_credentials() {
    let fixture = Fixture::new(&[(200, METADATA)]);
    let mut first = deployment("uploader", "p");
    first.api_base = Some("https://first.example".to_owned());
    first.storage.buckets.deployment = Some("docs".to_owned());
    let upload = prepare_jsonl(&fixture, &first, ApiLimits::default(), true)
        .await
        .unwrap();
    let mut other = deployment("other", "q");
    other.storage.buckets.deployment = Some("private".to_owned());
    let result = fixture
        .services()
        .execute(
            &OperationRequest::VertexService(VertexServiceRequest),
            &PreparedRequest::VertexService(other),
            ServiceOperation::File(upload, DEADLINE),
        )
        .await;
    assert!(matches!(result, Err(NativeError::WrongUpload)));
    assert!(fixture.executor.loads().is_empty());
    assert!(fixture.transport.seen().is_empty());
}

fn upload_deployment() -> PreparedRequest {
    let mut uploader = deployment("uploader", "p");
    uploader.storage.buckets.deployment = Some("docs".to_owned());
    uploader
        .storage
        .headers
        .insert("x-goog-user-project".to_owned(), "upload".to_owned());
    PreparedRequest::VertexService(uploader)
}

#[rstest]
#[case::converted(false, false)]
#[case::raw(true, false)]
#[case::oversized(true, true)]
#[tokio::test]
async fn jsonl_upload_applies_the_classifier_and_row_bindings(
    #[case] passthrough: bool,
    #[case] oversized: bool,
) {
    let mut limits = ApiLimits::default();
    if passthrough {
        limits.max_json_bytes = ORIGINAL.len().saturating_sub(usize::from(oversized));
    }
    let fixture = Fixture::new(&[(200, METADATA)]);
    let prepared = upload_deployment();
    let PreparedRequest::VertexService(entry) = &prepared else {
        panic!("expected Vertex deployment");
    };
    let prepared_upload = prepare_jsonl(&fixture, entry, limits, passthrough).await;
    if oversized {
        assert!(
            matches!(prepared_upload,Err(PreparationError::TooLarge(limit)) if limit == limits.max_json_bytes)
        );
        assert!(fixture.transport.seen().is_empty());
        return;
    }
    let operation = prepared_upload.unwrap();
    let result = fixture
        .services()
        .execute(
            &OperationRequest::VertexService(VertexServiceRequest),
            &prepared,
            ServiceOperation::File(operation, DEADLINE),
        )
        .await
        .unwrap();
    let OperationResult::VertexService(VertexServiceResult::File(uploaded)) = result else {
        panic!("expected upload");
    };
    assert_eq!(uploaded.id, ID);
    assert_eq!(uploaded.status, Some(FileStatus::Uploaded));
    check_upload(&fixture, passthrough);
}

fn check_upload(fixture: &Fixture, passthrough: bool) {
    let calls = fixture.transport.seen();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, Method::POST);
    assert!(calls[0].url.starts_with(
        "https://storage.googleapis.com/upload/storage/v1/b/docs/o?uploadType=media&name="
    ));
    assert_eq!(calls[0].authorization, "Bearer tok-uploader");
    assert_eq!(calls[0].billing.as_deref(), Some("upload"));
    let sent = str::from_utf8(&calls[0].body).unwrap();
    if passthrough {
        assert_eq!(sent, ORIGINAL);
    } else {
        assert_eq!(sent.lines().count(), 2);
        assert!(sent.contains("Explain"));
        assert!(sent.contains("Concise"));
        assert!(sent.contains("contents"));
        assert!(!sent.contains("developer"));
        assert!(!sent.contains("/v1/responses"));
    }
}

#[rstest]
#[case::disabled(true)]
#[case::converted(false)]
#[tokio::test]
async fn file_stream_changes_length_only_for_converted_output(#[case] disabled: bool) {
    let url = "https://storage.googleapis.com/storage/v1/b/docs/o/litellm-vertex-files%2Fpublishers%2Fgoogle%2Fmodels%2Fgemini-2.5-flash%2Fbatch.jsonl";
    let row=br#"{"request":{},"status":"","processed_time":"","response":{"candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}}"#;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_LENGTH, HeaderValue::from(row.len()));
    let parts: Vec<_> = row.chunks(13).map(|part| Ok(part.to_vec())).collect();
    let source = FileContentStreamingResult {
        stream: stream::iter(parts).boxed(),
        headers,
    };
    let context = ConversionContext {
        now: 10,
        ids: Box::new(Uuid::nil),
    };
    let reply = streamed(source, url, disabled, context, None)
        .await
        .unwrap();
    let ContentReply::Streamed(mut content) = reply else {
        panic!("expected a stream");
    };
    assert_eq!(content.headers.contains_key("content-length"), disabled);
    let body = content.stream.next().await.unwrap().unwrap();
    if disabled {
        assert_eq!(body.as_slice(), row);
    } else {
        let line = String::from_utf8(body).unwrap();
        assert!(line.contains("answer"));
        assert!(line.contains("choices"));
    }
    assert!(content.stream.next().await.is_none());
}

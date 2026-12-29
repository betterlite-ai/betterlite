#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::api::file_content_stream::target::{
    ContentLogger, ContentMode, ContentOperation, ContentReply, GenericContent, NewLogger,
};
use betterlite_core::api::file_http_content::config::ContentParams;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::gcs_mock::payload::MOCK_LOGGING_PAYLOAD;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_openai::batches::sdk::{Timeout, TimeoutError};
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::FileContentRequest;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture, ProjectOnlyMint};
use chrono::Utc;
use futures_util::StreamExt as _;
use http::HeaderMap;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use url::ParseError;
use uuid::Uuid;

use super::{
    Download, DownloadError, FileProviderConfig, GoogleCloudAuth, file_deployment, file_headers,
    open, streamed,
};

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn config() -> Arc<Config> {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    Arc::new(loader.load("").unwrap())
}

struct RecordedMint(AtomicUsize);

impl MintAccessToken for RecordedMint {
    fn mint<'mint>(
        &'mint self,
        credentials: Option<&'mint ConfiguredCredentials>,
        project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        assert_eq!(credentials.unwrap().as_text(), Some("selected.json"));
        assert_eq!(project, Some("selected"));
        self.0.fetch_add(1, Ordering::Relaxed);
        Box::pin(ready(Ok(AccessToken {
            token: SecretString::from("cache-token"),
            project: "selected".to_owned(),
        })))
    }
}

#[rstest]
#[case::cache(None, Some("Bearer cache-token"), 1)]
#[case::supplied(
    Some(SecretString::from("provided")),
    Some("Bearer configured-header"),
    0
)]
#[tokio::test]
async fn stream_uses_selected_vertex_auth(
    #[case] api_key: Option<SecretString>,
    #[case] authorization: Option<&str>,
    #[case] mints: usize,
) {
    let tokens = RecordedMint(AtomicUsize::new(0));
    let trusted = TrustedCredentials {
        values: BTreeMap::from([
            (
                "vertex_credentials".to_owned(),
                SecretString::from("selected.json"),
            ),
            ("vertex_project".to_owned(), SecretString::from("selected")),
            (
                "extra_headers".to_owned(),
                SecretString::from(
                    r#"{"Authorization":"Bearer configured-header","x-goog-user-project":"billing"}"#,
                ),
            ),
        ]),
    };
    let entry = file_deployment(&config(), &BTreeMap::new(), Some(&trusted), None).unwrap();
    let request = FileContentRequest {
        file_id: "gs://docs/f".to_owned(),
        extra_headers: IndexMap::new(),
        extra_body: IndexMap::new(),
        timeout: None,
    };
    let headers = file_headers(&entry, &BTreeMap::new(), api_key.as_ref(), &tokens)
        .await
        .unwrap();
    assert_eq!(
        headers
            .get("authorization")
            .map(|value| value.to_str().unwrap()),
        authorization
    );
    assert_eq!(headers["x-goog-user-project"], "billing");
    assert_eq!(tokens.0.load(Ordering::Relaxed), mints);
    assert!(
        !format!("{request:?} {trusted:?} {entry:?} {headers:?}").contains("configured-header")
    );
}

fn content_fixture(
    trusted: Option<&TrustedCredentials>,
) -> GenericContent<'_, FileProviderConfig, Download> {
    GenericContent {
        config: FileProviderConfig::VertexAi,
        params: ContentParams::default(),
        trusted,
        headers: BTreeMap::new(),
        logger: ContentLogger::Created(Box::new(NewLogger {
            call_type: "afile_content",
            start_time: Utc::now().fixed_offset(),
            litellm_call_id: "download".to_owned(),
            function_id: "read".to_owned(),
        })),
        client: None,
        mode: ContentMode {
            is_async: true,
            timeout: FineTuningTimeout::Seconds(10.0),
        },
    }
}

#[rstest]
#[case::buffered("docs", false)]
#[case::streamed("docs", true)]
#[case::other_buffered("other", false)]
#[case::other_streamed("other", true)]
#[tokio::test]
async fn downloads_use_the_selected_bucket_and_mock_transport(
    #[case] bucket: &str,
    #[case] streaming: bool,
) {
    let result = mock_download(bucket, streaming).await;
    if bucket == "other" {
        let Err(error @ (DownloadError::Target(_) | DownloadError::Buffered(_))) = result else {
            panic!("expected a bucket mismatch");
        };
        assert_eq!(
            error.to_string(),
            "file_id bucket does not match the configured storage bucket"
        );
        return;
    }
    let expected = serde_json::to_vec(&MOCK_LOGGING_PAYLOAD).unwrap();
    match result.unwrap() {
        ContentReply::Buffered(file) => {
            assert!(!streaming);
            assert_eq!(file.body, expected);
            assert_eq!(file.headers["content-length"], expected.len().to_string());
        }
        ContentReply::Streamed(mut file) => {
            assert!(streaming);
            let mut bytes = Vec::new();
            while let Some(chunk) = file.stream.next().await {
                let part = chunk.unwrap();
                assert!(part.len() <= 37);
                bytes.extend(part);
            }
            assert_eq!(bytes, expected);
        }
    }
}

async fn mock_download(bucket: &str, streaming: bool) -> Result<ContentReply, DownloadError> {
    let env = BTreeMap::from([
        ("GCS_MOCK".to_owned(), "true".to_owned()),
        ("GCS_MOCK_LATENCY_MS".to_owned(), "0".to_owned()),
        ("GCS_BUCKET_NAME".to_owned(), "other".to_owned()),
    ]);
    let trusted = TrustedCredentials {
        values: BTreeMap::from([("gcs_bucket_name".to_owned(), SecretString::from("docs"))]),
    };
    let content = content_fixture(Some(&trusted));
    let request = FileContentRequest {
        file_id: format!("gs://{bucket}/litellm-vertex-files/f"),
        extra_headers: IndexMap::new(),
        extra_body: IndexMap::from([("gcs_bucket_name".to_owned(), "other".to_owned())]),
        timeout: None,
    };
    let operation = read_operation(&request, streaming);
    let download = Download {
        config: config(),
        client: client(),
        environment: Arc::new(env),
        credentials: Arc::new(ProjectOnlyMint {
            project: "mock".to_owned(),
        }),
        buffered_auth: GoogleCloudAuth::default(),
        clock: || 10_u64,
        next_id: Uuid::nil,
    };
    download.read(&content, operation).await
}

const fn read_operation(request: &FileContentRequest, streaming: bool) -> ContentOperation<'_> {
    if streaming {
        ContentOperation::Streamed {
            request,
            chunk_size: NonZeroUsize::new(37),
        }
    } else {
        ContentOperation::Buffered { request }
    }
}

#[tokio::test]
async fn transformed_get_preserves_generation_and_removes_source_length() {
    let row = r#"{"request":{},"status":"","processed_time":"","response":{"candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}}"#;
    let server = serve(
        reply("200 OK", &[("x-goog-generation", "42")], row),
        Duration::ZERO,
    )
    .unwrap();
    let path = "/storage/v1/b/docs/o/litellm-vertex-files%2Fpublishers%2Fgoogle%2Fmodels%2Fgemini-2.5-flash%2Fpredictions.jsonl?alt=media";
    let url = format!("http://{}{path}", server.address);
    let source = open(
        &client(),
        &url,
        HeaderMap::new(),
        Timeout::Seconds(10.0),
        None,
    )
    .await
    .unwrap();
    let state = ConversionContext {
        now: 10,
        ids: Box::new(Uuid::nil),
    };
    let converted = streamed(source, &url, false, state, None).await.unwrap();
    let ContentReply::Streamed(mut content) = converted else {
        panic!("expected a stream")
    };
    assert_eq!(content.headers.get("x-goog-generation").unwrap(), "42");
    assert!(!content.headers.contains_key("content-length"));
    let bytes = content.stream.next().await.unwrap().unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("choices"));
    assert!(text.contains("answer"));
    assert!(text.contains(r#""created":10"#));
    assert!(text.contains("batch_req_00000000-0000-0000-0000-000000000000"));
    assert!(content.stream.next().await.is_none());
    assert_eq!(
        server.finish().unwrap().line,
        format!("GET {path} HTTP/1.1")
    );
}

#[tokio::test]
async fn invalid_stream_url_keeps_the_parse_error() {
    let result = open(
        &client(),
        "missing-host",
        HeaderMap::new(),
        Timeout::Seconds(10.0),
        None,
    )
    .await;
    assert!(matches!(
        result,
        Err(DownloadError::Files(FilesError::BaseUrl {
            source: ParseError::RelativeUrlWithoutBase
        }))
    ));
}

#[tokio::test]
async fn upstream_rejection_is_not_a_prediction_row() {
    let body = r#"{"error":{"message":"slow down","type":"rate_limit_error","param":"file","code":"quota"}}"#;
    let server = serve(reply("429 Too Many Requests", &[], body), Duration::ZERO).unwrap();
    let url = format!("http://{}/file", server.address);
    let result = open(
        &client(),
        &url,
        HeaderMap::new(),
        Timeout::Seconds(10.0),
        None,
    )
    .await;
    let Err(DownloadError::Files(FilesError::Status(details))) = result else {
        panic!("expected upstream status")
    };
    assert_eq!(details.status, 429);
    assert!(details.message.contains("slow down"));
    assert_eq!(details.code.as_deref(), Some("quota"));
    assert_eq!(details.param.as_deref(), Some("file"));
    assert_eq!(details.error_type.as_deref(), Some("rate_limit_error"));
    assert!(server.finish().unwrap().body.is_empty());
}

#[tokio::test]
async fn invalid_stream_deadline_keeps_the_timeout_error() {
    let result = open(
        &client(),
        "https://storage.googleapis.com/file",
        HeaderMap::new(),
        Timeout::Seconds(-1.0_f64),
        None,
    )
    .await;
    assert!(matches!(
        result,
        Err(DownloadError::Deadline(TimeoutError::Invalid { .. }))
    ));
}

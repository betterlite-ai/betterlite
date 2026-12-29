#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::file_content_stream::target::ContentReply;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::batches::sdk::Timeout;
use betterlite_openai::files::error::FilesError;
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use futures_util::StreamExt as _;
use http::HeaderMap;
use secrecy::SecretString;
use uuid::Uuid;

use super::{failure, open, read_settings, streamed};

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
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
    let source = open(&client(), &url, HeaderMap::new(), Timeout::Seconds(10.0))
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
    assert!(content.stream.next().await.is_none());
    assert_eq!(
        server.finish().unwrap().line,
        format!("GET {path} HTTP/1.1")
    );
}

#[tokio::test]
async fn upstream_rejection_is_not_a_prediction_row() {
    let body = r#"{"error":{"message":"slow down","type":"rate_limit_error","param":"file","code":"quota"}}"#;
    let server = serve(reply("429 Too Many Requests", &[], body), Duration::ZERO).unwrap();
    let url = format!("http://{}/file", server.address);
    let result = open(&client(), &url, HeaderMap::new(), Timeout::Seconds(10.0)).await;
    let Err(FilesError::Status(details)) = result else {
        panic!("expected upstream status")
    };
    assert_eq!(details.status, 429);
    assert!(details.message.contains("slow down"));
    assert_eq!(details.code.as_deref(), Some("quota"));
    assert_eq!(details.param.as_deref(), Some("file"));
    assert_eq!(details.error_type.as_deref(), Some("rate_limit_error"));
    assert!(server.finish().unwrap().body.is_empty());
}

#[test]
fn buffered_settings_and_internal_failures_keep_their_own_fields() {
    let secret = SecretString::from("chosen.json");
    let settings = read_settings("docs".to_owned(), Some(&secret));
    assert_eq!(
        settings.gcs_bucket_name,
        Some(Json::Text("docs".to_owned()))
    );
    assert_eq!(
        settings.vertex_credentials,
        Some(Json::Text("chosen.json".to_owned()))
    );
    assert!(settings.bucket_name.is_none());
    let FilesError::Status(details) = failure("bucket is required") else {
        panic!("expected status")
    };
    assert_eq!(details.status, 500);
    assert_eq!(details.message, "bucket is required");
}

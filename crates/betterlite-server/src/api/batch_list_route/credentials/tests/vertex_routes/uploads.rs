#![cfg(test)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::support::{
    CLEARED_UPLOAD_FIELDS, FILES, NAMED_UPLOAD_KEY, UPLOAD_HEADERS, app, call, named_upload,
    upstream,
};

#[rstest]
#[case::inline(FILES.to_owned(), Some("north"), "gemini-2.5-flash", true)]
#[case::named(
    named_upload(NAMED_UPLOAD_KEY),
    Some("north"),
    "gemini-2.5-flash",
    false
)]
#[case::wildcard(
    wildcard_upload(),
    Some("north/gemini-2.5-flash-lite"),
    "gemini-2.5-flash-lite",
    false
)]
#[case::provider(named_upload(NAMED_UPLOAD_KEY), None, "gemini-2.5-pro", false)]
#[tokio::test]
async fn gateway_posts_converted_jsonl_to_the_selected_bucket(
    #[case] scenario: String,
    #[case] route_model: Option<&str>,
    #[case] object_model: &str,
    #[case] minted: bool,
) {
    let metadata = r#"{"id":"docs/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;
    let server = serve(reply("200 OK", &[], metadata), Duration::ZERO).unwrap();
    let gateway = app(&scenario, &format!("http://{}", server.address));
    let body = call(
        gateway,
        upload_request(route_model, UPLOAD_ROW),
        StatusCode::OK,
    )
    .await;
    assert!(body.contains("uploaded"), "{body}");
    let captured = upstream(server).await;
    assert!(
        captured
            .line
            .starts_with("POST /upload/storage/v1/b/docs/o?")
    );
    assert!(
        captured
            .line
            .contains(&format!("models%2F{object_model}%2F"))
    );
    assert!(captured.body.contains("contents"));
    assert!(captured.body.contains("Explain"));
    assert_eq!(captured.head.contains("Bearer "), minted);
}

const UPLOAD_ROW: &str = r#"{"custom_id":"x","method":"POST","url":"/v1/responses","body":{"model":"gemini-2.5-pro","input":"Explain"}}"#;

fn upload_request(model: Option<&str>, input: &str) -> Request<Body> {
    let parts: Vec<_> = [("purpose", "batch"), ("file", input)]
        .into_iter()
        .chain(model.map(|name| ("model", name)))
        .map(|(name, data)| MultipartPart {
            name: name.to_owned(),
            data: data.as_bytes().to_vec(),
            file_name: (name == "file").then(|| "input.jsonl".to_owned()),
            content_type: (name == "file").then(|| "application/jsonl".to_owned()),
        })
        .collect();
    Request::post("/vertex_ai/v1/files")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "multipart/form-data; boundary=example")
        .body(Body::from(encode("example", &parts).unwrap()))
        .unwrap()
}

fn wildcard_upload() -> String {
    named_upload(NAMED_UPLOAD_KEY)
        .replace("model_name: north", "model_name: 'north/*'")
        .replace("model: vertex_ai/gemini-2.5-flash", "model: 'vertex_ai/*'")
}

#[rstest]
#[case::cleared(named_upload(CLEARED_UPLOAD_FIELDS), "selected-docs", "Bearer ")]
#[case::headers(
    named_upload(&format!("{NAMED_UPLOAD_KEY}, {UPLOAD_HEADERS}")),
    "docs",
    "Bearer configured-header"
)]
#[tokio::test]
async fn upload_uses_named_storage_and_authorization(
    #[case] scenario: String,
    #[case] bucket: &str,
    #[case] authorization: &str,
) {
    let response = r#"{"id":"test/litellm-vertex-files/f/1","name":"litellm-vertex-files/f","size":"42","timeCreated":"2024-01-01T00:00:00.000000Z"}"#;
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let gateway = app(&scenario, &format!("http://{}", server.address));
    let input = UPLOAD_ROW.replace("gemini-2.5-pro", "north");
    let request = upload_request(Some("north"), &input);
    call(gateway, request, StatusCode::OK).await;
    let captured = upstream(server).await;
    assert!(
        captured
            .line
            .starts_with(&format!("POST /upload/storage/v1/b/{bucket}/o?"))
    );
    assert!(captured.head.contains(authorization));
}

#[tokio::test]
async fn named_custom_endpoint_rejects_batch_upload() {
    let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", sink.local_addr().unwrap());
    let source = named_upload("api_key: named-key, custom_endpoint: true");
    let scenario = source.replace("env: {}", &format!("env: {{HTTPS_PROXY: '{address}'}}"));
    let row = r#"{"custom_id":"x","method":"POST","url":"/v1/chat/completions","body":{"model":"north","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"gs://docs/photo"}}]}]}}"#;
    let request = upload_request(Some("north"), row);
    let response = call(app(&scenario, &address), request, StatusCode::BAD_REQUEST).await;
    assert!(
        response.contains("batch prediction is not supported"),
        "{response}"
    );
    assert!(
        timeout(Duration::from_millis(50), sink.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn vertex_upload_preserves_upstream_rejection() {
    let response = r#"{"error":{"message":"bucket write quota exhausted","code":"quota"}}"#;
    let server = serve(
        reply(
            "429 Too Many Requests",
            &[("content-type", "application/json")],
            response,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let gateway = app(
        &named_upload(NAMED_UPLOAD_KEY),
        &format!("http://{}", server.address),
    );
    let body = call(
        gateway,
        upload_request(Some("north"), UPLOAD_ROW),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert!(body.contains("bucket write quota exhausted"), "{body}");
    assert!(
        upstream(server)
            .await
            .line
            .starts_with("POST /upload/storage/")
    );
}

#[tokio::test]
async fn direct_vertex_upload_without_team_reports_missing_bucket() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
env: {}
";
    let gateway = app(source, "http://127.0.0.1:1");
    let response = call(
        gateway,
        upload_request(None, UPLOAD_ROW),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        response.contains("GCS bucket_name is required"),
        "{response}"
    );
}

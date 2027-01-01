#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use tower::ServiceExt as _;

use super::{OCR, map, serving, state_from, user_config};
use crate::routes::tests::router;

const MULTIPART: &str = "multipart/form-data; boundary=report";

// Keep the proxy router uninstalled. Even the direct skill credentials point away from the test upstream.
async fn send(request: Request<Body>, status: StatusCode) -> JsonValue {
    let environment = BTreeMap::from([
        (
            "ANTHROPIC_API_BASE".to_owned(),
            "http://127.0.0.1:1".to_owned(),
        ),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-direct".to_owned()),
    ]);
    let state = state_from(
        "general_settings: {master_key: sk-master, allow_client_side_credentials: true}\nmodel_list: []\n",
        &environment,
    );
    let app = router(state, Router::new(), Router::new());
    let (parts, stream) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parts.status, status, "{body}");
    body
}

#[tokio::test]
async fn multipart_ocr_uses_the_json_config_and_the_uploaded_pdf() {
    let upstream = serving("application/json", OCR);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("scan", "mistral/mistral-ocr-latest", &base);
    let body = format!(
        "--report\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nscan\r\n\
         --report\r\nContent-Disposition: form-data; name=\"user_config\"\r\n\r\n{config}\r\n\
         --report\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\r\n\
         Content-Type: application/pdf\r\n\r\n%PDF-1.4\r\n--report--\r\n"
    );
    let request = Request::post("/v1/ocr")
        .header("authorization", "Bearer sk-master")
        .header("x-litellm-call-id", "scan:page")
        .header("content-type", MULTIPART)
        .body(Body::from(body))
        .unwrap();
    send(request, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/ocr "), "{}", sent.line);
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer user-key")
    );
    let fields = map(&sent.body);
    assert!(!fields.contains_key("user_config"));
    let url = fields
        .get("document")
        .and_then(|doc| doc.get("document_url"));
    assert_eq!(
        url.and_then(JsonValue::as_str),
        Some("data:application/pdf;base64,JVBERi0xLjQ=")
    );
}

#[tokio::test]
async fn delete_skill_uses_the_router_in_the_json_body() {
    let upstream = serving(
        "application/json",
        r#"{"id":"skill_1","type":"skill_deleted"}"#,
    );
    let base = format!("http://{}", upstream.address);
    let config = user_config("skills", "anthropic/claude-sonnet-4-5", &base);
    let body = format!(r#"{{"model":"skills","user_config":{config}}}"#);
    let request = Request::delete("/v1/skills/skill_1")
        .header("authorization", "Bearer sk-master")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    send(request, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("DELETE /v1/skills/skill_1"),
        "{}",
        sent.line
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-api-key: user-key")
    );
    assert!(!sent.line.contains("user_config"));
}

#[tokio::test]
async fn skill_creation_refuses_a_text_config_even_if_it_looks_like_json() {
    let form = concat!(
        "--report\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nskills\r\n",
        "--report\r\nContent-Disposition: form-data; name=\"user_config\"\r\n\r\n{\"model_list\":[]}\r\n",
        "--report\r\nContent-Disposition: form-data; name=\"display_title\"\r\n\r\nDemo\r\n",
        "--report\r\nContent-Disposition: form-data; name=\"files[]\"; filename=\"skill.zip\"\r\n",
        "Content-Type: application/zip\r\n\r\narchive-bytes\r\n--report--\r\n"
    );
    let request = Request::post("/v1/skills")
        .header("authorization", "Bearer sk-master")
        .header("content-type", MULTIPART)
        .body(Body::from(form))
        .unwrap();
    let body = send(request, StatusCode::BAD_REQUEST).await;
    let param = body.get("error").and_then(|error| error.get("param"));
    assert_eq!(param.and_then(JsonValue::as_str), Some("user_config"));
}

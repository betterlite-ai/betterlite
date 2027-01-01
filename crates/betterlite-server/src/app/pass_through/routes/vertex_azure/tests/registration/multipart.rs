use std::fmt::Write as _;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::api::request_form::values::{PartValue, UploadFile};
use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as ProviderRequest;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use serde_json::json;
use tokio::task::spawn_blocking;

use super::{MASTER_KEY, answered, loaded};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::request_form::decode_request_form;
use crate::routes::tests::{router, state_for};

const LIMIT: usize = 0x0010_0000;
const MULTIPART: &str = "multipart/form-data; boundary=docs";

fn milvus_app(target: &str) -> Router {
    let settings =
        format!("general_settings:\n  master_key: {MASTER_KEY}\n  max_request_size_mb: 1\n");
    let state = state_for(&loaded(&settings));
    let ps = PassThroughState::new(&state).unwrap();
    let catalog = &ps.ports.vector_registry.vector_stores;
    let store = json!({
        "vector_store_id":"vs-docs", "vector_store_name":"docs",
        "litellm_params":{"api_base":target, "api_key":"sk-milvus-test"}
    });
    let mut stores = VectorStoreRegistry::default();
    stores.add_store(serde_json::from_value(store).unwrap());
    *catalog.stores.write().unwrap() = Some(stores);
    let entry = json!({
        "id":"idx-docs", "index_name":"public-docs",
        "litellm_params":{"vector_store_name":"docs", "vector_store_index":"physical-docs"}
    });
    *catalog.indexes.write().unwrap() = Some(VectorStoreIndexRegistry {
        indexes: vec![serde_json::from_value(entry).unwrap()],
    });
    router(state, Router::new(), Router::new())
}

fn multipart(fields: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (name, value) in fields {
        write!(
            body,
            "--docs\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    body.push_str("--docs--\r\n");
    body
}

fn upload(media: &str, body: String) -> Request {
    Request::builder()
        .method("POST")
        .uri("/milvus/v2/vectordb/entities/search")
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, media)
        .header(header::CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .unwrap()
}

async fn forwarded(request: Request) -> ProviderRequest {
    let answer = reply("200 OK", &[("content-type", "application/json")], "{}");
    let provider = serve(answer, Duration::ZERO).unwrap();
    let app = milvus_app(&format!("http://{}", provider.address));
    let (status, text) = answered(&app, request).await;
    let result = spawn_blocking(move || provider.finish()).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = result.unwrap();
    assert!(
        received
            .line
            .starts_with("POST /v2/vectordb/entities/search")
    );
    received
}

fn received_parts(received: &ProviderRequest) -> Vec<(String, PartValue)> {
    let media = received
        .head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _value)| name.eq_ignore_ascii_case("content-type"))
        .unwrap()
        .1
        .trim();
    assert!(media.starts_with("multipart/form-data;"));
    let form = decode_request_form(
        received.body.as_bytes(),
        media.as_bytes(),
        &ApiLimits::default(),
    )
    .unwrap();
    form.items
        .into_iter()
        .map(|part| (part.name, part.value))
        .collect()
}

#[tokio::test]
async fn milvus_forwards_repeated_parts_and_only_the_authorized_collection() {
    let body = multipart(&[
        ("collectionName[]", "ignored-list"),
        ("collectionName", "ignored-alias"),
        ("tag", "alpha"),
        ("collectionName", "public-docs"),
        ("filter", "public-docs"),
        ("tag", "beta"),
    ]);
    let received = forwarded(upload(MULTIPART, body)).await;
    let expected = [
        ("tag", "alpha"),
        ("collectionName", "physical-docs"),
        ("filter", "public-docs"),
        ("tag", "beta"),
    ]
    .map(|(name, value)| (name.to_owned(), PartValue::Text(value.to_owned())));
    assert_eq!(received_parts(&received), expected);
}

#[tokio::test]
async fn milvus_sends_the_upload_with_the_authorized_collection() {
    let body = concat!(
        "--docs\r\nContent-Disposition: form-data; name=\"collectionName\"\r\n\r\npublic-docs\r\n",
        "--docs\r\nContent-Disposition: form-data; name=\"file\"; filename=\"docs.txt\"\r\n",
        "Content-Type: text/plain\r\n\r\npublic-docs\r\n--docs--\r\n",
    );
    let received = forwarded(upload(MULTIPART, body.to_owned())).await;
    let file = UploadFile {
        filename: "docs.txt".to_owned(),
        content_type: Some("text/plain".to_owned()),
        content: b"public-docs".to_vec(),
        size: Some(11),
    };
    let expected = [
        (
            "collectionName".to_owned(),
            PartValue::Text("physical-docs".to_owned()),
        ),
        ("file".to_owned(), PartValue::Upload(file)),
    ];
    assert_eq!(received_parts(&received), expected);
}

fn sized_form(size: usize) -> (String, String) {
    let collection = ("collectionName", "public-docs");
    let overhead = multipart(&[collection, ("data", "")]).len();
    let data = "x".repeat(size.checked_sub(overhead).unwrap());
    let body = multipart(&[collection, ("data", &data)]);
    assert_eq!(body.len(), size);
    (body, data)
}

#[rstest]
#[case::below(0x000F_FFF0)]
#[case::exact(LIMIT)]
#[tokio::test]
async fn accepted_multipart_can_expand_past_the_upload_limit(#[case] size: usize) {
    let (body, data) = sized_form(size);
    let received = forwarded(upload(MULTIPART, body)).await;
    assert!(received.body.len() > LIMIT);
    let expected = [
        (
            "collectionName".to_owned(),
            PartValue::Text("physical-docs".to_owned()),
        ),
        ("data".to_owned(), PartValue::Text(data)),
    ];
    assert_eq!(received_parts(&received), expected);
}

#[tokio::test]
async fn incoming_multipart_over_the_limit_is_refused() {
    let (body, _data) = sized_form(0x0010_0001);
    let app = milvus_app("http://127.0.0.1:9");
    let (status, text) = answered(&app, upload(MULTIPART, body)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
}

#[rstest]
#[case::json(
    "application/json",
    r#"{"collectionName":"public-docs","data":""#,
    r#""}"#
)]
#[case::form(
    "application/x-www-form-urlencoded",
    "collectionName=public-docs&data=",
    ""
)]
#[tokio::test]
async fn authorized_json_can_expand_past_the_upload_limit(
    #[case] media: &str,
    #[case] prefix: &str,
    #[case] suffix: &str,
) {
    let overhead = prefix.len().saturating_add(suffix.len());
    let data = "x".repeat(LIMIT.checked_sub(overhead).unwrap());
    let body = format!("{prefix}{data}{suffix}");
    assert_eq!(body.len(), LIMIT);
    let received = forwarded(upload(media, body)).await;
    assert!(received.body.len() > LIMIT);
    let parsed: JsonObject = serde_json::from_str(&received.body).unwrap();
    assert_eq!(parsed.get("collectionName"), Some(&json!("physical-docs")));
    assert_eq!(parsed.get("data"), Some(&json!(data)));
}

#[rstest]
#[case::different(r#"{"data":"inside","collectionName":"elsewhere"}"#)]
#[case::absent(r#"{"data":"inside"}"#)]
#[tokio::test]
async fn milvus_custom_body_keeps_the_authorized_collection(#[case] custom: &str) {
    let body =
        format!(r#"{{"collectionName":"public-docs","data":"outside","custom_body":{custom}}}"#);
    let received = forwarded(upload("application/json", body)).await;
    let parsed: JsonObject = serde_json::from_str(&received.body).unwrap();
    assert_eq!(parsed.get("collectionName"), Some(&json!("physical-docs")));
    assert_eq!(parsed.get("data"), Some(&json!("inside")));
    assert!(!parsed.contains_key("custom_body"));
}

#[tokio::test]
async fn empty_custom_body_preserves_the_payload_and_query() {
    let body = json!({
        "collectionName":"public-docs", "custom_body":{}, "data":"outside",
        "query_params":{"part":"first"}
    });
    let received = forwarded(upload("application/json", body.to_string())).await;
    assert!(received.line.contains("?part=first"));
    let parsed: JsonObject = serde_json::from_str(&received.body).unwrap();
    assert_eq!(parsed.get("collectionName"), Some(&json!("physical-docs")));
    assert_eq!(parsed.get("data"), Some(&json!("outside")));
}

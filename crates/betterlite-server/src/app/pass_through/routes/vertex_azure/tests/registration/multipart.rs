use std::fmt::Write as _;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_form::values::PartValue;
use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use serde_json::json;
use tokio::task::spawn_blocking;

use super::{MASTER_KEY, answered, keyed_state};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::request_form::decode_request_form;
use crate::routes::tests::router;

fn milvus_app(target: &str) -> Router {
    let state = keyed_state();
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

fn multipart_request() -> Request {
    let fields = [
        ("collectionName[]", "ignored-list"),
        ("collectionName", "ignored-alias"),
        ("tag", "alpha"),
        ("collectionName", "public-docs"),
        ("filter", "public-docs"),
        ("tag", "beta"),
    ];
    let mut body = String::new();
    for (name, value) in fields {
        write!(
            body,
            "--docs\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    body.push_str("--docs--\r\n");
    Request::builder()
        .method("POST")
        .uri("/milvus/v2/vectordb/entities/search")
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=docs")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn milvus_forwards_repeated_parts_and_only_the_authorized_collection() {
    let answer = reply("200 OK", &[("content-type", "application/json")], "{}");
    let provider = serve(answer, Duration::ZERO).unwrap();
    let app = milvus_app(&format!("http://{}", provider.address));
    let (status, text) = answered(&app, multipart_request()).await;
    let result = spawn_blocking(move || provider.finish()).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = result.unwrap();
    assert!(
        received
            .line
            .starts_with("POST /v2/vectordb/entities/search")
    );
    assert_parts(&received.head, &received.body);
}

fn assert_parts(headers: &str, body: &str) {
    let media = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _value)| name.eq_ignore_ascii_case("content-type"))
        .unwrap()
        .1
        .trim();
    assert!(media.starts_with("multipart/form-data;"));
    let form =
        decode_request_form(body.as_bytes(), media.as_bytes(), &ApiLimits::default()).unwrap();
    let values = form
        .items
        .into_iter()
        .map(|part| (part.name, part.value))
        .collect::<Vec<_>>();
    let expected = [
        ("tag", "alpha"),
        ("collectionName", "physical-docs"),
        ("filter", "public-docs"),
        ("tag", "beta"),
    ]
    .map(|(name, value)| (name.to_owned(), PartValue::Text(value.to_owned())));
    assert_eq!(values, expected);
}

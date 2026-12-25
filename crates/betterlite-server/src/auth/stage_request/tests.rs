#![cfg(test)]

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, header};
use betterlite_models::decisions::Json;

use super::StageRequest;

#[test]
fn route_is_decoded() {
    let request = Request::get("/v1/teams/a%20b").body(Body::empty()).unwrap();
    let facts = StageRequest::read(&request, None);
    assert_eq!(facts.route, "/v1/teams/a b");
}

#[test]
fn method_is_uppercased() {
    let request = Request::builder()
        .method(Method::from_bytes(b"post").unwrap())
        .uri("/v1/chat/completions")
        .body(Body::empty())
        .unwrap();
    let facts = StageRequest::read(&request, None);
    assert_eq!(facts.method.as_deref(), Some("POST"));
}

#[test]
fn json_body_parses_by_content_type() {
    let request = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::empty())
        .unwrap();
    let bytes = Bytes::from_static(br#"{"model":"gpt-4","stream":true}"#);
    let facts = StageRequest::read(&request, Some(&bytes));
    assert_eq!(
        facts.body.get("model"),
        Some(&Json::Text("gpt-4".to_owned()))
    );
    assert_eq!(facts.body.get("stream"), Some(&Json::Bool(true)));
}

#[test]
fn form_body_parses_by_content_type() {
    let request = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap();
    let bytes = Bytes::from_static(b"model=gpt-4&user=alice");
    let facts = StageRequest::read(&request, Some(&bytes));
    assert_eq!(
        facts.body.get("model"),
        Some(&Json::Text("gpt-4".to_owned()))
    );
    assert_eq!(
        facts.body.get("user"),
        Some(&Json::Text("alice".to_owned()))
    );
}

#[test]
fn other_body_type_is_empty() {
    let request = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::empty())
        .unwrap();
    let bytes = Bytes::from_static(b"not json");
    let facts = StageRequest::read(&request, Some(&bytes));
    assert!(facts.body.is_empty());
}

#[test]
fn query_and_headers_come_through() {
    let request = Request::get("/v1/chat/completions?model=gpt-4&user=alice")
        .header("x-litellm-tags", "team-a")
        .body(Body::empty())
        .unwrap();
    let facts = StageRequest::read(&request, None);
    assert_eq!(
        facts.query.get("model"),
        Some(&Json::Text("gpt-4".to_owned()))
    );
    assert_eq!(facts.query.get("user"), None);
    let tags = facts.headers.get("x-litellm-tags").unwrap();
    assert_eq!(tags.to_str().unwrap(), "team-a");
}

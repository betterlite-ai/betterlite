use axum::body::Body;

use super::super::request_facts::{RelayRejection, create_request_copy};
use super::support::request;

#[test]
fn request_copy_records_the_method_and_the_bare_request_target() {
    let built = request(
        "POST",
        "/v1/proxy/vllm/chat/completions?model=chat",
        &[],
        Body::empty(),
    );
    let copy = create_request_copy(&built);
    assert_eq!(copy.method, "POST");
    assert_eq!(copy.url, "/v1/proxy/vllm/chat/completions?model=chat");
    assert_eq!(
        copy.query_params.get("model").map(String::as_str),
        Some("chat")
    );
}

#[test]
fn request_copy_repeats_the_last_query_value_and_keeps_the_order() {
    let built = request("GET", "/v1/proxy?a=1&b=2&a=3", &[], Body::empty());
    let copy = create_request_copy(&built);
    assert_eq!(
        copy.query_params
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    assert_eq!(copy.query_params.get("a").map(String::as_str), Some("3"));
}

#[test]
fn request_copy_takes_the_url_authority_from_the_host_header() {
    let built = request(
        "GET",
        "/v1/x?y=1",
        &[("host", "api.example.com:4000")],
        Body::empty(),
    );
    let copy = create_request_copy(&built);
    assert_eq!(copy.url, "http://api.example.com:4000/v1/x?y=1");
}

#[test]
fn request_copy_takes_an_absolute_uri_authority_and_scheme() {
    let built = request(
        "GET",
        "https://up.example.com:8443/v1/x?y=1",
        &[("host", "ignored.example.com")],
        Body::empty(),
    );
    let copy = create_request_copy(&built);
    assert_eq!(copy.url, "https://up.example.com:8443/v1/x?y=1");
}

#[test]
fn request_copy_lowercases_header_names_and_keeps_the_first_value() {
    let built = request(
        "GET",
        "/v1/x",
        &[
            ("X-Repeat", "one"),
            ("x-repeat", "two"),
            ("X-Mixed-Case", "Value"),
        ],
        Body::empty(),
    );
    let copy = create_request_copy(&built);
    assert_eq!(
        copy.headers.get("x-repeat").map(String::as_str),
        Some("one")
    );
    assert_eq!(
        copy.headers.get("x-mixed-case").map(String::as_str),
        Some("Value")
    );
}

#[test]
fn request_copy_parses_every_cookie_header_with_later_names_overwriting() {
    let built = request(
        "GET",
        "/v1/x",
        &[
            ("cookie", "session=one; theme=dark"),
            ("cookie", "session=two"),
        ],
        Body::empty(),
    );
    let copy = create_request_copy(&built);
    assert_eq!(copy.cookies.get("session").map(String::as_str), Some("two"));
    assert_eq!(copy.cookies.get("theme").map(String::as_str), Some("dark"));
    assert_eq!(copy.cookies.len(), 2);
}

#[test]
fn request_copy_owns_its_maps() {
    let built = request(
        "GET",
        "/v1/x?a=1",
        &[("x-test", "one"), ("cookie", "session=one")],
        Body::empty(),
    );
    let mut copy = create_request_copy(&built);
    copy.headers.insert("x-test".to_owned(), "two".to_owned());
    copy.cookies.insert("session".to_owned(), "two".to_owned());
    copy.query_params.insert("a".to_owned(), "2".to_owned());
    let again = create_request_copy(&built);
    assert_eq!(again.headers.get("x-test").map(String::as_str), Some("one"));
    assert_eq!(
        again.cookies.get("session").map(String::as_str),
        Some("one")
    );
    assert_eq!(again.query_params.get("a").map(String::as_str), Some("1"));
}

#[test]
fn relay_rejection_is_the_detail_object_with_its_error() {
    let rejection = RelayRejection {
        error: "deployment 'x' is not served".to_owned(),
    };
    assert_eq!(
        serde_json::to_value(rejection).unwrap(),
        serde_json::json!({"error": "deployment 'x' is not served"})
    );
}

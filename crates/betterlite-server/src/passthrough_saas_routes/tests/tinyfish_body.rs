use std::collections::BTreeSet;

use axum::http::StatusCode;
use rstest::rstest;

use super::support::{TestDeps, call, detail_text, request};
use crate::passthrough_saas_routes::tinyfish::tinyfish_body_fields;

const JSON_OBJECT_DETAIL: &str =
    "TinyFish requests must be a JSON object body sent with Content-Type: application/json.";
const ENVELOPE_DETAIL: &str = "Request fields [custom_body, query_params, stream] are LiteLLM pass-through envelope controls and are not accepted on the TinyFish route. Send the native TinyFish request body; streaming is determined by the endpoint.";

#[rstest]
#[case::a_text_type("text/plain", r#"{"goal": "x"}"#)]
#[case::a_form_type("application/x-www-form-urlencoded", "goal=x")]
#[case::an_unparseable_json_body("application/json", r#"{"goal": "#)]
#[case::a_json_list("application/json", "[]")]
#[case::a_json_string("application/json", "\"goal\"")]
#[case::a_json_null("application/json", "null")]
#[tokio::test]
async fn tinyfish_body_answers_400_for_a_body_it_cannot_read(
    #[case] content_type: &str,
    #[case] body: &str,
) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, response) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some(content_type),
            body.as_bytes(),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(detail_text(&response), JSON_OBJECT_DETAIL);
    assert!(deps.credentials.calls().is_empty());
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn tinyfish_body_rejects_an_empty_body_sent_as_a_non_json_type() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, response) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some("text/plain"),
            b"",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(detail_text(&response), JSON_OBJECT_DETAIL);
}

#[tokio::test]
async fn tinyfish_body_answers_400_naming_the_sorted_envelope_fields() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, response) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some("application/json"),
            br#"{"stream": true, "custom_body": {}, "query_params": {}}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(detail_text(&response), ENVELOPE_DETAIL);
    assert!(deps.credentials.calls().is_empty());
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn tinyfish_body_rejects_envelope_fields_on_every_allowed_post_path() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, response) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/runs/run-1/cancel",
            Some("application/json"),
            br#"{"stream": true}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(detail_text(&response).starts_with("Request fields [stream] are "));
    assert!(deps.routes.calls().is_empty());
}

#[rstest]
#[case::a_missing_content_type(None, r#"{"goal": "x"}"#)]
#[case::a_json_type_with_parameters(Some("application/json; charset=utf-8"), r#"{"goal": "x"}"#)]
#[case::an_empty_json_body(Some("application/json"), "")]
#[tokio::test]
async fn tinyfish_body_forwards_a_readable_body(
    #[case] content_type: Option<&str>,
    #[case] body: &str,
) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            content_type,
            body.as_bytes(),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls().len(), 1);
}

#[tokio::test]
async fn tinyfish_body_ignores_the_body_of_a_get_request() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "GET",
            "/tinyfish/v1/runs/run-1",
            Some("text/plain"),
            b"not json",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls().len(), 1);
}

#[test]
fn tinyfish_body_fields_reads_the_top_level_keys_only() {
    let fields = tinyfish_body_fields(
        "application/json",
        br#"{"goal": {"nested": true}, "url": "https://example.com"}"#,
    )
    .expect("the object decodes");
    assert_eq!(
        fields,
        BTreeSet::from(["goal".to_owned(), "url".to_owned()])
    );
}

#[test]
fn tinyfish_body_fields_returns_an_empty_set_for_an_empty_body() {
    assert_eq!(
        tinyfish_body_fields("application/json", b""),
        Some(BTreeSet::new())
    );
    assert_eq!(tinyfish_body_fields("", b""), Some(BTreeSet::new()));
}

#[rstest]
#[case::a_text_type("text/plain")]
#[case::a_form_type("application/x-www-form-urlencoded")]
#[case::a_json_lookalike("application/jsonx")]
fn tinyfish_body_fields_rejects_a_non_json_content_type(#[case] content_type: &str) {
    assert_eq!(tinyfish_body_fields(content_type, b"{}"), None);
    assert_eq!(tinyfish_body_fields(content_type, b""), None);
}

#[rstest]
#[case::invalid_json(r#"{"goal": "#)]
#[case::a_list("[]")]
#[case::a_number("1")]
#[case::a_string("\"x\"")]
#[case::a_boolean("true")]
#[case::null("null")]
fn tinyfish_body_fields_rejects_a_non_object_body(#[case] body: &str) {
    assert_eq!(
        tinyfish_body_fields("application/json", body.as_bytes()),
        None
    );
}

#[test]
fn tinyfish_body_fields_accepts_a_missing_content_type() {
    assert_eq!(
        tinyfish_body_fields("", br#"{"goal": "x"}"#),
        Some(BTreeSet::from(["goal".to_owned()]))
    );
}

#[test]
fn tinyfish_body_fields_accepts_a_json_content_type_with_parameters() {
    assert_eq!(
        tinyfish_body_fields("Application/JSON; charset=utf-8", br#"{"goal": "x"}"#),
        Some(BTreeSet::from(["goal".to_owned()]))
    );
}

#[test]
fn tinyfish_body_fields_keeps_a_last_duplicate_key() {
    let fields = tinyfish_body_fields("application/json", br#"{"goal": 1, "goal": 2}"#)
        .expect("the object decodes");
    assert_eq!(fields, BTreeSet::from(["goal".to_owned()]));
}

use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_policy::records::JsonObject;
use rstest::rstest;

use crate::policy_crud_routes::request::{
    decode_attachment_create, decode_policy_create, decode_policy_update,
};

#[test]
fn body_policy_create_accepts_a_full_body() {
    let request = decode_policy_create(
        br#"{"policy_name":"p1","inherit":"base","description":"d","guardrails_add":["g1"],"guardrails_remove":["g2"],"condition":{"model":"gpt-4o"},"pipeline":{"mode":"pre_call"}}"#,
    )
    .expect("a valid body");
    assert_eq!(request.policy_name, "p1");
    assert_eq!(request.inherit.as_deref(), Some("base"));
    assert_eq!(request.description.as_deref(), Some("d"));
    assert_eq!(request.guardrails_add, Some(vec!["g1".to_owned()]));
    assert_eq!(request.guardrails_remove, Some(vec!["g2".to_owned()]));
    let condition = request.condition.expect("a condition");
    assert_eq!(condition.model.as_deref(), Some("gpt-4o"));
    let pipeline = request.pipeline.expect("a pipeline");
    let expected =
        serde_json::from_str::<JsonObject>(r#"{"mode":"pre_call"}"#).expect("a JSON object");
    assert_eq!(pipeline, expected);
}

#[test]
fn body_policy_create_ignores_unknown_fields() {
    let request = decode_policy_create(
        br#"{"policy_name":"p1","unknown_field":1,"definition_location":"config"}"#,
    )
    .expect("a valid body");
    assert_eq!(request.policy_name, "p1");
}

#[rstest]
#[case::missing("{}", "Field required")]
#[case::null(r#"{"policy_name":null}"#, "invalid type: null, expected a string")]
#[case::wrong_type(r#"{"policy_name":5}"#, "invalid type: integer `5`, expected a string")]
#[test]
fn body_policy_create_rejects_an_invalid_policy_name(#[case] body: &str, #[case] expected: &str) {
    let error = decode_policy_create(body.as_bytes()).expect_err("a rejected body");
    assert!(error.to_string().starts_with(expected), "{error}");
}

#[test]
fn body_policy_create_rejects_a_non_object_pipeline() {
    let error = decode_policy_create(br#"{"policy_name":"p1","pipeline":[]}"#)
        .expect_err("a rejected body");
    assert!(
        error
            .to_string()
            .starts_with("invalid type: sequence, expected a map"),
        "{error}"
    );
}

#[test]
fn body_policy_update_accepts_an_empty_body() {
    let request = decode_policy_update(b"{}").expect("a valid body");
    assert_eq!(request.policy_name, None);
    assert_eq!(request.inherit, None);
    assert_eq!(request.description, None);
    assert_eq!(request.guardrails_add, None);
    assert_eq!(request.guardrails_remove, None);
    assert_eq!(request.condition, None);
    assert_eq!(request.pipeline, None);
}

#[test]
fn body_policy_update_rejects_a_non_list_field() {
    let error = decode_policy_update(br#"{"guardrails_add":"g1"}"#).expect_err("a rejected body");
    assert!(
        error
            .to_string()
            .starts_with("invalid type: string \"g1\", expected a sequence"),
        "{error}"
    );
}

#[test]
fn body_policy_update_ignores_unknown_fields() {
    let request = decode_policy_update(br#"{"unknown":true}"#).expect("a valid body");
    assert_eq!(request.description, None);
}

#[rstest]
#[case::empty("", "Field required")]
#[case::null("null", "Field required")]
#[case::truncated("{", "JSON decode error")]
#[case::trailing(r#"{"description":"d"} x"#, "JSON decode error")]
#[test]
fn body_policy_update_rejects_malformed_bytes(#[case] body: &str, #[case] expected: &str) {
    let error = decode_policy_update(body.as_bytes()).expect_err("a rejected body");
    assert_eq!(error.to_string(), expected);
}

#[test]
fn body_attachment_create_accepts_a_full_body() {
    let request = decode_attachment_create(
        br#"{"policy_name":"p1","scope":"team","teams":["t"],"keys":["k"],"models":["m"],"tags":["g"],"priority":-2147483648,"default":true}"#,
    )
    .expect("a valid body");
    assert_eq!(request.policy_name, "p1");
    assert_eq!(request.scope.as_deref(), Some("team"));
    assert_eq!(request.teams, Some(vec!["t".to_owned()]));
    assert_eq!(request.keys, Some(vec!["k".to_owned()]));
    assert_eq!(request.models, Some(vec!["m".to_owned()]));
    assert_eq!(request.tags, Some(vec!["g".to_owned()]));
    assert_eq!(request.priority, Some(i32::MIN));
    assert!(request.default);
}

#[test]
fn body_attachment_create_requires_a_policy_name() {
    let error = decode_attachment_create(b"{}").expect_err("a rejected body");
    assert_eq!(error.to_string(), "Field required");
}

#[rstest]
#[case::minimum("-2147483648", Some(i32::MIN))]
#[case::maximum("2147483647", Some(i32::MAX))]
#[case::too_high("2147483648", None)]
#[case::too_low("-2147483649", None)]
#[test]
fn body_attachment_create_enforces_the_int32_priority_bounds(
    #[case] priority: &str,
    #[case] expected: Option<i32>,
) {
    let body = format!(r#"{{"policy_name":"p1","priority":{priority}}}"#);
    let decoded = decode_attachment_create(body.as_bytes());
    let Some(expected_priority) = expected else {
        let rejected = decoded.expect_err("a rejected body");
        assert!(
            rejected.to_string().starts_with("invalid value: integer"),
            "{rejected}"
        );
        return;
    };
    let request = decoded.expect("a valid body");
    assert_eq!(request.priority, Some(expected_priority));
}

#[test]
fn body_attachment_create_rejects_a_non_boolean_default() {
    let error = decode_attachment_create(br#"{"policy_name":"p1","default":"yes"}"#)
        .expect_err("a rejected body");
    assert!(
        error
            .to_string()
            .starts_with("invalid type: string \"yes\", expected a boolean"),
        "{error}"
    );
}

#[test]
fn body_attachment_create_rejects_a_non_string_list() {
    let error = decode_attachment_create(br#"{"policy_name":"p1","teams":[1]}"#)
        .expect_err("a rejected body");
    assert!(
        error
            .to_string()
            .starts_with("invalid type: integer `1`, expected a string"),
        "{error}"
    );
}

#[test]
fn body_decoders_answer_422_for_invalid_bytes() {
    assert_eq!(
        decode_policy_create(b"")
            .unwrap_err()
            .into_response()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        decode_policy_update(b"")
            .unwrap_err()
            .into_response()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        decode_attachment_create(b"")
            .unwrap_err()
            .into_response()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

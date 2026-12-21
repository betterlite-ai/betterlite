#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::{
    BARE_RATE_LIMIT_HEADERS, DetailBody, WireField, allowed_response_headers,
    is_unsafe_header_name, project_provider_headers,
};

fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

enum Operation {
    Filter,
    Project,
    AllowedFromResponse,
    AllowedFromExplicit,
}

#[rstest]
#[case::drops_raw_set_cookie(Operation::Filter, &[("set-cookie", "a=b")], &[])]
#[case::drops_raw_cors_origin(Operation::Filter, &[("access-control-allow-origin", "*")], &[])]
#[case::drops_prefixed_cookie(Operation::Filter, &[("llm_provider-set-cookie", "a=b")], &[])]
#[case::drops_prefixed_cors(Operation::Filter, &[("llm_provider-access-control-allow-origin", "*")], &[])]
#[case::keeps_other_prefixed_header(
    Operation::Filter,
    &[("llm_provider-x-request-id", "abc")],
    &[("llm_provider-x-request-id", "abc")]
)]
#[case::keeps_prefixed_framing_header(
    Operation::Filter,
    &[("llm_provider-content-length", "12")],
    &[("llm_provider-content-length", "12")]
)]
#[case::keeps_bare_rate_limit_header(
    Operation::Filter,
    &[("x-ratelimit-limit-requests", "100")],
    &[("x-ratelimit-limit-requests", "100")]
)]
#[case::projects_unprefixed_header(
    Operation::Project,
    &[("x-request-id", "abc")],
    &[("llm_provider-x-request-id", "abc")]
)]
#[case::does_not_double_prefix(
    Operation::Project,
    &[("llm_provider-x-request-id", "abc")],
    &[("llm_provider-x-request-id", "abc")]
)]
#[case::projects_bare_rate_limit_headers_alongside_the_prefixed_copy(
    Operation::Project,
    &[("x-ratelimit-limit-requests", "100")],
    &[("x-ratelimit-limit-requests", "100"), ("llm_provider-x-ratelimit-limit-requests", "100")]
)]
#[case::response_headers_are_projected_then_filtered(
    Operation::AllowedFromResponse,
    &[("set-cookie", "a=b"), ("x-request-id", "abc")],
    &[("llm_provider-x-request-id", "abc")]
)]
#[case::explicit_headers_bypass_projection(
    Operation::AllowedFromExplicit,
    &[("retry-after", "5"), ("set-cookie", "a=b")],
    &[("retry-after", "5")]
)]
fn error_types_error_type_tests_behavior(
    #[case] operation: Operation,
    #[case] input: &[(&str, &str)],
    #[case] expected: &[(&str, &str)],
) {
    let actual = match operation {
        Operation::Filter => map(input)
            .into_iter()
            .filter(|(name, _)| !is_unsafe_header_name(name))
            .collect(),
        Operation::Project => project_provider_headers(&map(input)),
        Operation::AllowedFromResponse => allowed_response_headers(&BTreeMap::new(), &map(input)),
        Operation::AllowedFromExplicit => allowed_response_headers(&map(input), &BTreeMap::new()),
    };
    assert_eq!(actual, map(expected));
}

#[rstest]
#[case::limit_requests("x-ratelimit-limit-requests", true)]
#[case::remaining_requests("x-ratelimit-remaining-requests", true)]
#[case::limit_tokens("x-ratelimit-limit-tokens", true)]
#[case::remaining_tokens("x-ratelimit-remaining-tokens", true)]
#[case::case_insensitive("X-RateLimit-Limit-Requests", true)]
#[case::other_header("x-request-id", false)]
#[case::prefixed_rate_limit_header("llm_provider-x-ratelimit-limit-requests", false)]
fn is_bare_rate_limit_header_matches_only_the_four_openai_headers(
    #[case] name: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        BARE_RATE_LIMIT_HEADERS.contains(&name.to_lowercase().as_str()),
        expected
    );
}

#[test]
fn missing_wire_field_serializes_as_the_literal_none_string() {
    assert_eq!(serde_json::to_value(WireField::MISSING).unwrap(), "None");
}

#[test]
fn null_wire_field_serializes_as_json_null() {
    assert_eq!(
        serde_json::to_value(WireField::Null).unwrap(),
        serde_json::Value::Null
    );
}

#[test]
fn text_wire_field_serializes_as_the_string_it_holds() {
    assert_eq!(
        serde_json::to_value(WireField::Text("throttling_error".to_owned())).unwrap(),
        "throttling_error"
    );
}

#[rstest]
#[case::explicit_precedence("retry-after", "5", true)]
#[case::unsafe_cookie("set-cookie", "secret", false)]
#[case::unsafe_cors("access-control-allow-origin", "https://evil.example", false)]
#[case::prefixed_cookie("llm_provider-set-cookie", "secret", false)]
fn error_normalization_tests_behavior(
    #[case] name: &str,
    #[case] value: &str,
    #[case] allowed: bool,
) {
    let explicit = BTreeMap::from([(name.to_owned(), value.to_owned())]);
    let vendor = BTreeMap::from([("retry-after".to_owned(), "99".to_owned())]);
    let headers = allowed_response_headers(&explicit, &vendor);
    assert_eq!(
        headers.get(name).map(String::as_str),
        allowed.then_some(value)
    );
    assert!(!headers.contains_key("llm_provider-retry-after"));
}

#[derive(serde::Serialize)]
struct DetailError {
    error: &'static str,
}

#[derive(serde::Serialize)]
struct LocatedIssue {
    loc: [&'static str; 2],
}

#[test]
fn detail_body_text_serializes_under_detail() {
    let body = DetailBody {
        detail: "Not Found",
    };
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        r#"{"detail":"Not Found"}"#
    );
}

#[test]
fn detail_body_object_serializes_under_detail() {
    let body = DetailBody {
        detail: DetailError {
            error: "budget not found",
        },
    };
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        r#"{"detail":{"error":"budget not found"}}"#
    );
}

#[test]
fn detail_body_list_serializes_under_detail() {
    let body = DetailBody {
        detail: [LocatedIssue {
            loc: ["query", "x"],
        }],
    };
    assert_eq!(
        serde_json::to_string(&body).unwrap(),
        r#"{"detail":[{"loc":["query","x"]}]}"#
    );
}

#[path = "call_id/tests.rs"]
mod call_id;

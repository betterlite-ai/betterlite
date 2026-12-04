#![cfg(test)]

use super::{auth_is_admission_cred, raw_header_value, should_strip_caller_auth};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

fn server(fields: &str) -> MCPServer {
    serde_json::from_str(&format!(
        r#"{{"server_id":"one","name":"one","transport":"http",{fields}}}"#
    ))
    .unwrap()
}

fn headers(items: &[(&str, &str)]) -> Vec<(String, SecretString)> {
    items
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SecretString::from((*value).to_owned())))
        .collect()
}

fn auth(fields: &str) -> UserAPIKeyAuth {
    let decoded = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

#[rstest]
#[case::absent(None, None, "{}", false)]
#[case::key(None, None, r#"{"api_key":"hash"}"#, true)]
#[case::empty_key(None, None, r#"{"api_key":""}"#, false)]
#[case::empty_header(Some(""), Some("Bearer upstream"), r#"{"api_key":"hash"}"#, true)]
#[case::distinct(
    Some("Bearer gateway"),
    Some("Bearer upstream"),
    r#"{"api_key":"hash"}"#,
    false
)]
#[case::same(Some("Bearer gateway"), Some("gateway"), "{}", true)]
#[case::separate(Some("gateway"), None, r#"{"api_key":"hash"}"#, false)]
fn admission(
    #[case] explicit: Option<&str>,
    #[case] bearer: Option<&str>,
    #[case] principal: &str,
    #[case] expected: bool,
) {
    let mut incoming = Vec::new();
    if let Some(value) = explicit {
        incoming.extend(headers(&[("X-LiteLLM-Api-Key", value)]));
    }
    if let Some(value) = bearer {
        incoming.extend(headers(&[("AUTHORIZATION", value)]));
    }
    assert_eq!(
        auth_is_admission_cred(&incoming, Some(&auth(principal))).unwrap(),
        expected
    );
}

#[rstest]
#[case::ordinary(r#""auth_type":"api_key""#, None, false)]
#[case::obo(r#""auth_type":"oauth2_token_exchange""#, Some("gateway"), true)]
#[case::m2m(
    r#""auth_type":"oauth2","oauth2_flow":"client_credentials""#,
    Some("gateway"),
    true
)]
#[case::byok_oauth(r#""auth_type":"oauth2","is_byok":true"#, None, false)]
#[case::unrelated_delegate(
    r#""auth_type":"api_key","delegate_auth_to_upstream":true"#,
    None,
    false
)]
#[case::migrated(r#""auth_type":"oauth2""#, Some("gateway"), true)]
#[case::delegated(r#""auth_type":"oauth_delegate""#, None, true)]
#[case::delegated_separate(r#""auth_type":"oauth_delegate""#, Some("gateway"), false)]
#[case::legacy_delegate(
    r#""auth_type":"oauth2","delegate_auth_to_upstream":true""#,
    None,
    true
)]
#[case::passthrough(
    r#""oauth_passthrough":true,"extra_headers":["Authorization"]"#,
    None,
    true
)]
#[case::passthrough_separate(
    r#""oauth_passthrough":true,"extra_headers":["Authorization"]"#,
    Some("gateway"),
    false
)]
#[case::true_passthrough(r#""auth_type":"true_passthrough""#, None, false)]
fn strip_rules(
    #[case] fields: &str,
    #[case] admission_header: Option<&str>,
    #[case] expected: bool,
) {
    let mut incoming = headers(&[("Authorization", "Bearer upstream")]);
    if let Some(value) = admission_header {
        incoming.extend(headers(&[("x-litellm-api-key", value)]));
    }
    assert_eq!(
        should_strip_caller_auth(&server(fields), &incoming, None).unwrap(),
        expected
    );
}

#[test]
fn anonymous_passthrough() {
    let incoming = headers(&[("Authorization", "first"), ("authorization", "last")]);
    assert_eq!(
        raw_header_value(&incoming, "authorization")
            .unwrap()
            .expose_secret(),
        "first"
    );
    assert!(raw_header_value(&incoming, "Authorization").is_none());
    let upstream = server(r#""oauth_passthrough":true,"extra_headers":["Authorization"]"#);
    assert!(!should_strip_caller_auth(&upstream, &incoming, Some(&auth("{}"))).unwrap());
    assert!(
        should_strip_caller_auth(&upstream, &incoming, Some(&auth(r#"{"api_key":"key"}"#)))
            .unwrap()
    );
    let repeated = headers(&[
        ("authorization", "Bearer key"),
        ("x-litellm-api-key", "key"),
    ]);
    assert!(should_strip_caller_auth(&upstream, &repeated, None).unwrap());
    assert!(
        should_strip_caller_auth(&server(r#""auth_type":"oauth_delegate""#), &repeated, None)
            .unwrap()
    );
    assert!(!auth_is_admission_cred(&[], None).unwrap());
}

mod forwarding;
mod lifecycle;

#[rstest]
#[case::ordinary(r#""auth_type":"api_key""#, false)]
#[case::true_passthrough(r#""auth_type":"true_passthrough""#, true)]
#[case::delegate(r#""auth_type":"oauth_delegate""#, true)]
#[case::legacy_delegate(r#""auth_type":"oauth2","delegate_auth_to_upstream":true""#, true)]
#[case::oauth_unset(r#""auth_type":"oauth2""#, false)]
#[case::m2m(
    r#""auth_type":"oauth2","delegate_auth_to_upstream":true,"oauth2_flow":"client_credentials""#,
    false
)]
#[case::passthrough(r#""oauth_passthrough":true,"extra_headers":["Authorization"]"#, true)]
fn fanout(#[case] fields: &str, #[case] expected: bool) {
    let target = server(r#""auth_type":"none""#);
    let mut other = server(fields);
    other.fields.server_id = "two".to_owned();
    assert_eq!(super::consumes_caller_auth(&other), expected);
    assert_eq!(
        super::caller_auth_fans_out(&target, Some(&[other])),
        expected
    );
    assert!(!super::caller_auth_fans_out(&target, None));
    assert!(!super::caller_auth_fans_out(&target, Some(&[])));
    assert!(!super::caller_auth_fans_out(
        &target,
        Some(&[server(fields)])
    ));
}

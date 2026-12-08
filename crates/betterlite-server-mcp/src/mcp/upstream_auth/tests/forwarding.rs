#![cfg(test)]
use super::super::openapi::{
    ServerAuth, format_byok_openapi_auth, openapi_forwarded_headers, passthrough_token,
    resolve_openapi_credential, resolve_openapi_tool_auth,
};
use super::super::tokens::{
    extract_bearer_token, extract_subject_token, obo_retry_applies, obo_subject_token,
};
use super::super::{Headers, client_forwarded_auth_headers, take_forwarded_authorization};
use super::{auth, headers, server};
use betterlite_mcp::credentials::AuthValue;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;

#[rstest]
#[case::api_key("api_key", "ApiKey secret", "ApiKey secret")]
#[case::basic("basic", "Basic secret", "Basic secret")]
#[case::bearer("oauth2", "Bearer secret", "Bearer secret")]
#[case::raw("api_key", "secret", "ApiKey secret")]
#[case::raw_basic("basic", "secret", "Basic secret")]
#[case::other("none", "secret", "Bearer secret")]
fn formats_byok(#[case] kind: &str, #[case] value: &str, #[case] expected: &str) {
    let upstream = server(&format!(r#""auth_type":"{kind}""#));
    assert_eq!(
        format_byok_openapi_auth(&upstream, &SecretString::from(value)).expose_secret(),
        expected
    );
}

#[test]
fn openapi_precedence() {
    let upstream = server(
        r#""alias":"alias","auth_type":"oauth_delegate","extra_headers":["AUTHORIZATION","X-Tenant","missing"]"#,
    );
    let incoming = headers(&[("authorization", "Bearer gateway"), ("x-tenant", "old")]);
    let byok = SecretString::from("fallback");
    let selected: Headers = headers(&[("authorization", "Basic exact"), ("X-Tenant", "new")])
        .into_iter()
        .collect();
    let per_server = BTreeMap::from([("alias".to_owned(), selected)]);
    let result = resolve_openapi_tool_auth(
        &upstream,
        Some(&byok),
        ServerAuth::ByAlias(&per_server),
        &incoming,
        None,
    )
    .unwrap();
    assert_eq!(result.authorization.unwrap().expose_secret(), "Basic exact");
    let forwarded = result.forwarded.unwrap();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded["X-Tenant"].expose_secret(), "new");
    assert_eq!(
        passthrough_token(result.credential.as_ref())
            .unwrap()
            .expose_secret(),
        "Basic exact"
    );
}

#[test]
fn openapi_fallback() {
    let upstream = server(r#""auth_type":"oauth_delegate""#);
    let byok = SecretString::from("fallback");
    let no_auth = AuthValue::Headers(headers(&[("X-Tenant", "new")]).into_iter().collect());
    let fallback = resolve_openapi_credential(&upstream, Some(&byok), Some(&no_auth), None);
    assert_eq!(
        fallback.authorization.unwrap().expose_secret(),
        "Bearer fallback"
    );
    assert_eq!(
        passthrough_token(fallback.credential.as_ref())
            .unwrap()
            .expose_secret(),
        "fallback"
    );
    let legacy = AuthValue::Text(SecretString::from("Token exact"));
    let result_legacy = resolve_openapi_credential(&upstream, Some(&byok), Some(&legacy), None);
    assert_eq!(
        result_legacy.authorization.unwrap().expose_secret(),
        "Token exact"
    );
    assert_eq!(
        passthrough_token(result_legacy.credential.as_ref())
            .unwrap()
            .expose_secret(),
        "Token exact"
    );
}

#[test]
fn forwarded_case_and_empty() {
    let upstream = server(r#""auth_type":"none","extra_headers":["Authorization","X-Tenant"]"#);
    let raw = headers(&[
        ("authorization", "first"),
        ("Authorization", "last"),
        ("x-tenant", ""),
    ]);
    let forwarded = openapi_forwarded_headers(&upstream, &raw, None)
        .unwrap()
        .unwrap();
    assert_eq!(forwarded["Authorization"].expose_secret(), "last");
    assert_eq!(forwarded["X-Tenant"].expose_secret(), "");
    assert!(
        openapi_forwarded_headers(&upstream, &[], None)
            .unwrap()
            .is_none()
    );
    assert!(
        openapi_forwarded_headers(&server(r#""extra_headers":[]"#), &raw, None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn empty_credentials() {
    let upstream = server(r#""auth_type":"none""#);
    let empty = SecretString::from("");
    let result = resolve_openapi_credential(
        &upstream,
        Some(&empty),
        Some(&AuthValue::Text(empty.clone())),
        None,
    );
    assert!(result.authorization.is_none());
    assert!(result.credential.is_none());
    assert!(result.forwarded.is_none());
    assert!(passthrough_token(Some(&AuthValue::Text(empty))).is_none());
    assert!(passthrough_token(Some(&AuthValue::Headers(Headers::new()))).is_none());
    assert!(passthrough_token(None).is_none());
    let empty_header = AuthValue::Headers(headers(&[("Authorization", "")]).into_iter().collect());
    let chosen = resolve_openapi_credential(&upstream, None, Some(&empty_header), None);
    assert_eq!(chosen.authorization.unwrap().expose_secret(), "");
    assert_eq!(
        passthrough_token(chosen.credential.as_ref())
            .unwrap()
            .expose_secret(),
        ""
    );
}

#[rstest]
#[case::empty(&[])]
#[case::extra(&[("X-Tenant", "extra")])]
fn empty_byok_map(#[case] entries: &[(&str, &str)]) {
    let upstream = server(r#""auth_type":"api_key""#);
    let empty = SecretString::from("");
    let selected = AuthValue::Headers(headers(entries).into_iter().collect());
    let result = resolve_openapi_credential(&upstream, Some(&empty), Some(&selected), None);
    assert!(result.authorization.is_none());
    assert!(
        matches!(result.credential, Some(AuthValue::Text(value)) if value.expose_secret().is_empty())
    );
    assert_eq!(result.forwarded.is_some(), !entries.is_empty());
}

#[test]
fn client_headers_and_pop() {
    let upstream = server(r#""auth_type":"oauth_delegate""#);
    let oauth: Headers = headers(&[("aUtHoRiZaTiOn", "Bearer upstream"), ("X-Other", "keep")])
        .into_iter()
        .collect();
    let removed = client_forwarded_auth_headers(&upstream, Some(&oauth), &[], None)
        .unwrap()
        .unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed["X-Other"].expose_secret(), "keep");
    let kept = client_forwarded_auth_headers(
        &upstream,
        Some(&oauth),
        &headers(&[("x-litellm-api-key", "key")]),
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(kept.len(), 2);
    assert!(
        client_forwarded_auth_headers(&upstream, None, &[], None)
            .unwrap()
            .is_none()
    );
    assert!(
        client_forwarded_auth_headers(&upstream, Some(&Headers::new()), &[], None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn pop_authorization() {
    let oauth = headers(&[("aUtHoRiZaTiOn", "Bearer upstream"), ("X-Other", "keep")])
        .into_iter()
        .collect();
    let (value, rest) = take_forwarded_authorization(Some(&oauth));
    assert_eq!(value.unwrap().expose_secret(), "Bearer upstream");
    assert_eq!(rest.unwrap().len(), 1);
    assert!(take_forwarded_authorization(None).1.is_none());
    assert!(
        take_forwarded_authorization(Some(&Headers::new()))
            .1
            .unwrap()
            .is_empty()
    );
    let single = headers(&[("Authorization", "token")]).into_iter().collect();
    assert!(take_forwarded_authorization(Some(&single)).1.is_none());
}

#[rstest]
#[case::exact("Authorization", "Bearer oauth", Some("oauth"))]
#[case::lower("authorization", "Bearer oauth", Some("raw"))]
#[case::empty("Authorization", "", None)]
#[case::virtual_key("Authorization", "Bearer sk-secret", None)]
fn subject_extraction(#[case] name: &str, #[case] value: &str, #[case] expected: Option<&str>) {
    let oauth = headers(&[(name, value)]).into_iter().collect();
    let raw = headers(&[("AUTHORIZATION", "Bearer raw")]);
    let result = extract_subject_token(Some(&oauth), &raw, None).unwrap();
    assert_eq!(result.as_ref().map(ExposeSecret::expose_secret), expected);
    assert!(
        extract_subject_token(Some(&oauth), &raw, Some(&auth(r#"{"api_key":"hash"}"#)))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        extract_bearer_token(None, &raw).unwrap().expose_secret(),
        "raw"
    );
    assert!(extract_bearer_token(None, &[]).is_none());
    assert!(extract_subject_token(None, &[], None).unwrap().is_none());
}

#[rstest]
#[case::obo("oauth2_token_exchange", (true, false))]
#[case::jag("oauth2_id_jag", (false, true))]
#[case::other("oauth2", (false, false))]
fn obo_modes(#[case] kind: &str, #[case] expected: (bool, bool)) {
    let (extracts, retry_without) = expected;
    let upstream = server(&format!(r#""auth_type":"{kind}""#));
    let raw = headers(&[("Authorization", "Bearer subject")]);
    let subject = obo_subject_token(&upstream, &raw, None).unwrap();
    assert_eq!(subject.is_some(), extracts);
    assert_eq!(obo_retry_applies(&upstream, None), retry_without);
    assert_eq!(
        obo_retry_applies(&upstream, Some(&SecretString::from(""))),
        retry_without
    );
    assert_eq!(
        obo_retry_applies(&upstream, Some(&SecretString::from("subject"))),
        extracts || retry_without
    );
}

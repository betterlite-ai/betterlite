#![cfg(test)]

use super::{preview_origin, stage_server_test};
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;

#[rstest]
#[case::absent(None, None)]
#[case::empty(Some(""), None)]
#[case::invalid(Some("https://["), None)]
#[case::relative(Some("test-host/path"), None)]
#[case::ftp(Some("ftp://test-host"), None)]
#[case::ws(Some("ws://test-host"), None)]
#[case::file(Some("file:///test-path"), None)]
#[case::hostless(Some("https://"), None)]
#[case::https(Some("https://TEST-host:443/path"), Some(("https", "test-host", None)))]
#[case::http(Some("http://test-host:80/path"), Some(("http", "test-host", None)))]
#[case::port(Some("https://test-host:8443/path"), Some(("https", "test-host", Some(8443))))]
fn origins(#[case] input: Option<&str>, #[case] expected: Option<(&str, &str, Option<u16>)>) {
    assert_eq!(
        preview_origin(input),
        expected.map(|(scheme, host, port)| (scheme.to_owned(), host.to_owned(), port))
    );
}

pub(super) fn registry() -> ServerRegistry {
    ServerRegistry::new(RegistrySettings { public_mcp_servers: Vec::new(), public_hub_strict: false, internal_ip_ranges: None }, Vec::new(), vec![serde_json::from_str(r#"{"server_id":"test-saved","name":"test-server","transport":"http","url":"https://test-host/path","authentication_token":"test-secret","client_id":"test-client","protocol_version":"2025-06-18"}"#).unwrap()])
}

#[rstest]
#[case::same("https://test-host/other", true)]
#[case::case_and_default("https://TEST-HOST:443/other", true)]
#[case::host("https://test-other/path", false)]
#[case::scheme("http://test-host/path", false)]
#[case::port("https://test-host:444/path", false)]
#[case::invalid("broken", false)]
fn secret_inheritance(#[case] url: &str, #[case] inherits: bool) {
    let mut request: NewMCPServerRequest =
        serde_json::from_str(r#"{"server_id":"test-saved","auth_type":"api_key"}"#).unwrap();
    request.url = Some(url.to_owned());
    let staged = stage_server_test(request, &RawHeaders::default(), &registry()).unwrap();
    assert_eq!(staged.request.credentials.is_some(), inherits);
    match staged.mcp_auth_header {
        Some(AuthValue::Text(secret)) => {
            assert!(inherits);
            assert_eq!(secret.expose_secret(), "test-secret");
        }
        None => assert!(!inherits),
        Some(AuthValue::Headers(_)) => panic!("a stored credential is text"),
    }
    let info: BTreeMap<String, JsonValue> =
        serde_json::from_str(&serde_json::to_string(&staged.request.mcp_info.unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        info.get("protocol_version"),
        Some(&JsonValue::String("2025-06-18".to_owned()))
    );
}

#[rstest]
#[case::api_key("api_key", (true, false))]
#[case::bearer("bearer_token", (true, false))]
#[case::basic("basic", (true, false))]
#[case::authorization("authorization", (true, false))]
#[case::token("token", (true, false))]
#[case::oauth("oauth2", (false, true))]
#[case::passthrough("true_passthrough", (false, true))]
#[case::delegate("oauth_delegate", (false, true))]
#[case::none("none", (false, false))]
#[case::aws("aws_sigv4", (false, false))]
#[case::exchange("oauth2_token_exchange", (false, false))]
#[case::jag("oauth2_id_jag", (false, false))]
fn selects_credentials(#[case] auth: &str, #[case] expected: (bool, bool)) {
    let (secret, oauth) = expected;
    let request = serde_json::from_str(&format!(
        r#"{{"auth_type":"{auth}","credentials":{{"auth_value":"test-explicit"}}}}"#
    ))
    .unwrap();
    let headers = RawHeaders::from_pairs(&[
        (b"x-litellm-api-key", b"test-proxy"),
        (b"authorization", b"Bearer test-upstream"),
    ])
    .unwrap();
    let staged = stage_server_test(request, &headers, &registry()).unwrap();
    assert_eq!(staged.mcp_auth_header.is_some(), secret);
    assert_eq!(staged.oauth2_headers.is_some(), oauth);
    if let Some(selected) = staged.oauth2_headers {
        assert_eq!(
            selected.get("Authorization").unwrap().expose_secret(),
            "Bearer test-upstream"
        );
    }
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
fn admission_key_never_forwarded(#[case] primary: Option<&str>) {
    let mut pairs: Vec<(&[u8], &[u8])> = vec![(b"authorization", b"test-proxy-key")];
    if let Some(value) = primary {
        pairs.push((b"x-litellm-api-key", value.as_bytes()));
    }
    let request = serde_json::from_str(r#"{"auth_type":"oauth2"}"#).unwrap();
    let staged = stage_server_test(
        request,
        &RawHeaders::from_pairs(&pairs).unwrap(),
        &registry(),
    )
    .unwrap();
    assert!(staged.oauth2_headers.is_none());
}

#[rstest]
#[case::oauth(Some("oauth2"))]
#[case::none(Some("none"))]
#[case::absent(None)]
fn nonsecret_inherits_cross_origin(#[case] auth: Option<&str>) {
    let mut request: NewMCPServerRequest =
        serde_json::from_str(r#"{"server_id":"test-saved","url":"https://test-other"}"#).unwrap();
    request.auth_type = auth.map(|value| value.parse().unwrap());
    let staged = stage_server_test(request, &RawHeaders::default(), &registry()).unwrap();
    assert_eq!(
        staged.request.credentials.unwrap().client_id,
        Some(Some("test-client".to_owned()))
    );
    assert!(staged.mcp_auth_header.is_none());
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::unknown(Some("test-unknown"))]
fn unknown_server_preserves_request(#[case] id: Option<&str>) {
    let mut request: NewMCPServerRequest =
        serde_json::from_str(r#"{"auth_type":"api_key","url":"https://test-host"}"#).unwrap();
    request.server_id = id.map(str::to_owned);
    let before = serde_json::to_string(&request).unwrap();
    let staged = stage_server_test(request, &RawHeaders::default(), &registry()).unwrap();
    assert_eq!(serde_json::to_string(&staged.request).unwrap(), before);
}

#[test]
fn preserves_protocol_and_metadata() {
    let request = serde_json::from_str(r#"{"server_id":"test-saved","mcp_info":{"protocol_version":"2024-11-05","owner":"test-owner"}}"#).unwrap();
    let staged = stage_server_test(request, &RawHeaders::default(), &registry()).unwrap();
    let info: BTreeMap<String, JsonValue> =
        serde_json::from_str(&serde_json::to_string(&staged.request.mcp_info.unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        info.get("protocol_version"),
        Some(&JsonValue::String("2024-11-05".to_owned()))
    );
    assert_eq!(
        info.get("owner"),
        Some(&JsonValue::String("test-owner".to_owned()))
    );
}

#[test]
fn hostless_saved_server_never_inherits() {
    let saved = ServerRegistry::new(RegistrySettings { public_mcp_servers: Vec::new(), public_hub_strict: false, internal_ip_ranges: None }, vec![serde_json::from_str(r#"{"server_id":"test-saved","name":"test-hostless","transport":"stdio","authentication_token":"test-secret"}"#).unwrap()], Vec::new());
    let request = serde_json::from_str(
        r#"{"server_id":"test-saved","auth_type":"api_key","mcp_info":{"owner":"test-owner"}}"#,
    )
    .unwrap();
    let staged = stage_server_test(request, &RawHeaders::default(), &saved).unwrap();
    assert!(staged.request.credentials.is_none());
    assert!(staged.mcp_auth_header.is_none());
    assert_eq!(
        serde_json::to_string(&staged.request.mcp_info).unwrap(),
        r#"{"owner":"test-owner","protocol_version":"auto"}"#
    );
}

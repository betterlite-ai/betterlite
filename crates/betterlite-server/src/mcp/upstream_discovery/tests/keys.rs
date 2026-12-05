#![cfg(test)]
use super::super::key::{DiscoveryKey, discovery_key};
use super::support::{request, server};
use crate::mcp::upstream_auth::Headers;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::credentials::AuthValue;
use rstest::rstest;
use secrecy::SecretString;

#[rstest]
#[case::required(r#", "auth_type":"oauth2""#)]
#[case::delegated(r#", "delegate_auth_to_upstream":true"#)]
#[case::exchange(r#", "auth_type":"oauth2_token_exchange""#)]
#[case::jag(r#", "auth_type":"oauth2_id_jag""#)]
#[case::user_env(
    r#", "static_headers":{"token":"${SECRET}"},"env_vars":[{"name":"SECRET","scope":"user"}]"#
)]
fn per_user_identity(#[case] extra: &str) {
    let server = server(extra);
    let alice: UserAPIKeyAuth =
        serde_json::from_str(r#"{"user_id":"alice","api_key":"key-a"}"#).unwrap();
    let bob: UserAPIKeyAuth =
        serde_json::from_str(r#"{"user_id":"bob","api_key":"key-a"}"#).unwrap();
    let rotated: UserAPIKeyAuth =
        serde_json::from_str(r#"{"user_id":"alice","api_key":"key-b"}"#).unwrap();
    let mut request = request(&server, &[]);
    let anonymous = discovery_key(&request, None).unwrap();
    assert!(anonymous.1.is_some());
    request.caller.auth = Some(&alice);
    let first = discovery_key(&request, None).unwrap();
    request.caller.auth = Some(&bob);
    assert_ne!(first, discovery_key(&request, None).unwrap());
    request.caller.auth = Some(&rotated);
    assert_ne!(first, discovery_key(&request, None).unwrap());
    assert_ne!(first, anonymous);
}
#[test]
fn shared_key_ignores_identity() {
    let server = server("");
    let mut request = request(&server, &[]);
    let auth: UserAPIKeyAuth = serde_json::from_str(r#"{"user_id":"alice"}"#).unwrap();
    request.caller.auth = Some(&auth);
    request.subject_token = Some(SecretString::from(""));
    request.stdio_env = Some(Headers::new());
    let empty = AuthValue::Text(SecretString::from(""));
    request.mcp_auth_header = Some(&empty);
    assert_eq!(
        discovery_key(&request, Some("fingerprint")).unwrap(),
        DiscoveryKey("s".to_owned(), None)
    );
}
#[rstest]
#[case::header(0, "829ab97ea01ed9b2e4f208d157c945c4d4160bd2daec04d16cd8eeb1703ed86f")]
#[case::header_map(1, "07c5f09f3900baa56081e4301833657230d4f35854531382a6e04d5565ba2060")]
#[case::extra(2, "38139d857bbf05d760e267845b670982c5aeb039bc5896069e8697d5ab374f80")]
#[case::environment(3, "7ec3745382493d4f94a0af187792c8f4fd4cdce9a404f235e2c716edab6db509")]
#[case::subject(4, "0f00f1b46ad47c290010ee2cf237bbfca01a9914c299b7a885bf57cde3639dba")]
fn credential_inputs_partition(#[case] dimension: u8, #[case] digest: &str) {
    let server = server("");
    let mut request = request(&server, &[]);
    let headers = Headers::from([("token".to_owned(), SecretString::from("secret"))]);
    let auth = match dimension {
        1 => AuthValue::Headers(headers.clone()),
        _ => AuthValue::Text(SecretString::from("secret")),
    };
    match dimension {
        0 | 1 => request.mcp_auth_header = Some(&auth),
        2 => request.extra_headers = headers,
        3 => request.stdio_env = Some(headers),
        4 => request.subject_token = Some(SecretString::from("secret")),
        _ => unreachable!(),
    }
    let first = discovery_key(&request, Some("one")).unwrap();
    assert_eq!(first.1.as_deref(), Some(digest));
    assert_ne!(first, discovery_key(&request, Some("two")).unwrap());
    let principal: UserAPIKeyAuth = serde_json::from_str(r#"{"user_id":"unrelated"}"#).unwrap();
    request.caller.auth = Some(&principal);
    assert_eq!(first, discovery_key(&request, Some("one")).unwrap());
}

#[test]
fn scoped_material_keeps_empties() {
    let server = server(r#", "auth_type":"oauth2""#);
    let mut request = request(&server, &[]);
    let absent = discovery_key(&request, None).unwrap();
    let empty_text = AuthValue::Text(SecretString::from(""));
    request.mcp_auth_header = Some(&empty_text);
    let text = discovery_key(&request, None).unwrap();
    assert_ne!(absent, text);
    let empty_map = AuthValue::Headers(Headers::new());
    request.mcp_auth_header = Some(&empty_map);
    assert_ne!(text, discovery_key(&request, None).unwrap());
    request.mcp_auth_header = None;
    request.stdio_env = Some(Headers::new());
    assert_ne!(absent, discovery_key(&request, None).unwrap());
    request.stdio_env = None;
    request.subject_token = Some(SecretString::from(""));
    assert_ne!(absent, discovery_key(&request, None).unwrap());
}

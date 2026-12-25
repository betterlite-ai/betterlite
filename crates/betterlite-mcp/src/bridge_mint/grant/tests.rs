#![cfg(test)]
use super::{
    TokenResponse, UpstreamGrantRejection, grant_from_token_response, upstream_refresh_credential,
};
use rstest::rstest;
use secrecy::ExposeSecret as _;

#[rstest]
#[case::non_object("[]", UpstreamGrantRejection::NoAccessToken)]
#[case::missing("{}", UpstreamGrantRejection::NoAccessToken)]
#[case::empty(r#"{"access_token":""}"#, UpstreamGrantRejection::NoAccessToken)]
#[case::expired(
    r#"{"access_token":"access","expires_in":0}"#,
    UpstreamGrantRejection::ExpiredLifetime
)]
fn rejects(#[case] input: &str, #[case] expected: UpstreamGrantRejection) {
    let response: TokenResponse = serde_json::from_str(input).unwrap();
    assert_eq!(grant_from_token_response(&response).unwrap_err(), expected);
}
#[rstest]
#[case::default(r#"{"access_token":"a","refresh_token":"r"}"#, "Bearer", None, None)]
#[case::explicit(
    r#"{"access_token":"a","token_type":"MAC","scope":"read","expires_in":2.9}"#,
    "MAC",
    Some("read"),
    Some(2)
)]
#[case::empty(
    r#"{"access_token":"a","token_type":"","scope":"","expires_in":"bad"}"#,
    "Bearer",
    None,
    None
)]
fn grants(
    #[case] input: &str,
    #[case] kind: &str,
    #[case] scope: Option<&str>,
    #[case] expiry: Option<i64>,
) {
    let response: TokenResponse = serde_json::from_str(input).unwrap();
    let grant = grant_from_token_response(&response).unwrap();
    assert_eq!(grant.access_token.expose_secret(), "a");
    assert_eq!(grant.token_type, kind);
    assert_eq!(grant.scope.as_deref(), scope);
    assert_eq!(grant.expires_in, expiry);
    assert!(grant.refresh_token.is_none());
}
#[rstest]
#[case::missing("{}", false)]
#[case::empty(r#"{"refresh_token":""}"#, false)]
#[case::expired(r#"{"refresh_token":"r","refresh_expires_in":0}"#, false)]
#[case::live(r#"{"refresh_token":"r","scope":"read","refresh_expires_in":1}"#, true)]
fn refreshes(#[case] input: &str, #[case] expected: bool) {
    let response: TokenResponse = serde_json::from_str(input).unwrap();
    let refresh = upstream_refresh_credential(&response);
    assert_eq!(refresh.is_some(), expected);
    if let Some(credential) = refresh {
        assert_eq!(credential.refresh_token.expose_secret(), "r");
        assert_eq!(credential.scope.as_deref(), Some("read"));
        assert_eq!(credential.expires_in, Some(1));
    }
}
#[test]
fn refresh_unknown_lifetime_uses_envelope_default() {
    let response =
        serde_json::from_str(r#"{"refresh_token":"r","refresh_expires_in":"bad","scope":false}"#)
            .unwrap();
    let refresh = upstream_refresh_credential(&response).unwrap();
    assert_eq!(refresh.refresh_token.expose_secret(), "r");
    assert!(refresh.expires_in.is_none());
    assert!(refresh.scope.is_none());
}

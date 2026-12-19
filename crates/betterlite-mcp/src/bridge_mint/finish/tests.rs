#![cfg(test)]
use super::{BridgeMintReady, BridgeTokenResponse as _, finish_bridge_mint};
use crate::bridge_mint::error::BridgeMintError;
use crate::bridge_mint::grant::TokenResponse;
use crate::envelope::models::SubjectType;
use crate::envelope::{EnvelopeIdentity, EnvelopeKeys, open_envelope, open_refresh_envelope};
use betterlite_secrets::secret_codec::OsNonces;
use chrono::DateTime;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

fn ready() -> BridgeMintReady {
    BridgeMintReady {
        identity: EnvelopeIdentity {
            server_id: "server".to_owned(),
            subject_type: SubjectType::UserId,
            subject: "user".to_owned(),
        },
        keys: EnvelopeKeys::new(
            SecretString::from("01234567890123456789012345678901"),
            SecretString::from("encryption"),
        )
        .unwrap(),
    }
}
#[rstest]
#[case::whole(0, 10)]
#[case::fraction(1, 9)]
fn opens_both_envelopes(#[case] nanos: u32, #[case] expiry: i64) {
    let context = ready();
    let now = DateTime::from_timestamp(1_780_000_000, nanos).unwrap();
    let response: TokenResponse = serde_json::from_str(r#"{"access_token":"access","refresh_token":"refresh","scope":"read","expires_in":10,"refresh_expires_in":20}"#).unwrap();
    let result = finish_bridge_mint(&context, "server", &response, now, &OsNonces).unwrap();
    assert_eq!(result.expires_in, expiry);
    let opened = open_envelope(result.access_token.expose_secret(), &context.keys, now).unwrap();
    assert_eq!(opened.identity, context.identity);
    assert_eq!(opened.grant.access_token.expose_secret(), "access");
    assert_eq!(opened.grant.scope.as_deref(), Some("read"));
    assert_eq!(opened.grant.expires_in, Some(10));
    assert!(opened.grant.refresh_token.is_none());
    let refresh = open_refresh_envelope(
        result.refresh_token.as_ref().unwrap().expose_secret(),
        &context.keys,
        now,
    )
    .unwrap();
    assert_eq!(refresh.identity, context.identity);
    assert_eq!(refresh.refresh.refresh_token.expose_secret(), "refresh");
    assert_eq!(refresh.refresh.scope.as_deref(), Some("read"));
    assert_eq!(refresh.refresh.expires_in, Some(20));
    assert!(
        serde_json::to_string(&result.body())
            .unwrap()
            .contains("\"token_type\":\"Bearer\"")
    );
}
#[rstest]
#[case::missing("{}", BridgeMintError::NoUpstreamToken)]
#[case::expired(
    r#"{"access_token":"a","expires_in":0}"#,
    BridgeMintError::UpstreamTokenExpired
)]
#[case::unrepresentable(
    r#"{"access_token":"a","expires_in":1e100}"#,
    BridgeMintError::UpstreamLifetimeUnrepresentable
)]
fn rejects_upstream(#[case] input: &str, #[case] expected: BridgeMintError) {
    let response = serde_json::from_str(input).unwrap();
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    assert_eq!(
        finish_bridge_mint(&ready(), "server", &response, now, &OsNonces).unwrap_err(),
        expected
    );
}
#[rstest]
#[case::absent(r#"{"access_token":"a"}"#)]
#[case::dead(r#"{"access_token":"a","refresh_token":"r","refresh_expires_in":-1}"#)]
fn access_only(#[case] input: &str) {
    let response = serde_json::from_str(input).unwrap();
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    let result = finish_bridge_mint(&ready(), "server", &response, now, &OsNonces).unwrap();
    assert_eq!(result.expires_in, 3600);
    assert!(result.refresh_token.is_none());
    assert!(
        !serde_json::to_string(&result.body())
            .unwrap()
            .contains("refresh_token")
    );
}
#[test]
fn oversized_refresh_degrades_but_access_fails() {
    let huge = "x".repeat(20_000);
    let now = DateTime::from_timestamp(1_780_000_000, 0).unwrap();
    let response = serde_json::from_str(&format!(
        r#"{{"access_token":"a","refresh_token":"{huge}"}}"#
    ))
    .unwrap();
    assert!(
        finish_bridge_mint(&ready(), "server", &response, now, &OsNonces)
            .unwrap()
            .refresh_token
            .is_none()
    );
    let oversized = serde_json::from_str(&format!(r#"{{"access_token":"{huge}"}}"#)).unwrap();
    assert_eq!(
        finish_bridge_mint(&ready(), "server", &oversized, now, &OsNonces).unwrap_err(),
        BridgeMintError::TooLarge
    );
}
#[test]
fn subsecond_lifetime_reports_zero_remaining() {
    let context = ready();
    let now = DateTime::from_timestamp(1_780_000_000, 500_000_000).unwrap();
    let response = serde_json::from_str(r#"{"access_token":"a","expires_in":0.4}"#).unwrap();
    let result = finish_bridge_mint(&context, "server", &response, now, &OsNonces).unwrap();
    assert_eq!(result.expires_in, 0);
}

#![cfg(test)]
use super::super::tests::key;
use super::{AdmissionErrorCode, explicit_credential_matches_envelope, is_auth_admission_error};
use betterlite_mcp::envelope::{EnvelopeIdentity, models::SubjectType};
use rstest::rstest;

#[rstest]
#[case::presented(
    SubjectType::KeyHash,
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    true
)]
#[case::stored(SubjectType::KeyHash, "hashed-jwt-stored", true)]
#[case::different(SubjectType::KeyHash, "other", false)]
#[case::user(SubjectType::UserId, "owner", true)]
#[case::wrong_user(SubjectType::UserId, "other", false)]
fn envelope_matches(
    #[case] subject_type: SubjectType,
    #[case] subject: &str,
    #[case] expected: bool,
) {
    let auth = key(r#"{"token":"hashed-jwt-stored","user_id":"owner"}"#);
    let identity = EnvelopeIdentity {
        server_id: "server".to_owned(),
        subject_type,
        subject: subject.to_owned(),
    };
    assert_eq!(
        explicit_credential_matches_envelope(&auth, "", &identity),
        expected
    );
}
#[test]
fn envelope_missing_user() {
    let identity = EnvelopeIdentity {
        server_id: "server".to_owned(),
        subject_type: SubjectType::UserId,
        subject: String::new(),
    };
    assert!(!explicit_credential_matches_envelope(
        &key("{}"),
        "",
        &identity
    ));
}
#[rstest]
#[case::http401(AdmissionErrorCode::HttpStatus(401), true)]
#[case::http403(AdmissionErrorCode::HttpStatus(403), false)]
#[case::proxy401(AdmissionErrorCode::ProxyCode(Some("401")), true)]
#[case::whitespace(AdmissionErrorCode::ProxyCode(Some(" +00401 \t")), true)]
#[case::other(AdmissionErrorCode::ProxyCode(Some("403")), false)]
#[case::text(AdmissionErrorCode::ProxyCode(Some("abc")), false)]
#[case::none(AdmissionErrorCode::ProxyCode(None), false)]
#[case::empty(AdmissionErrorCode::ProxyCode(Some("")), false)]
#[case::underscore(AdmissionErrorCode::ProxyCode(Some("4_01")), false)]
#[case::unicode(AdmissionErrorCode::ProxyCode(Some("\u{664}\u{660}\u{661}")), false)]
fn admission_error_code(#[case] code: AdmissionErrorCode<'_>, #[case] expected: bool) {
    assert_eq!(is_auth_admission_error(code), expected);
}

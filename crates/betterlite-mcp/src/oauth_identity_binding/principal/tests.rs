#![cfg(test)]

use rstest::rstest;

use crate::oauth_identity_binding::RejectionCode;
use crate::oauth_identity_binding::principal::{
    caller_principal, principals_match, upstream_principal,
};
use crate::oauth_identity_binding::tests::support::{
    FakeUsers, claims, main_binding, sub_binding, worked_binding,
};
use crate::server_record::MCPOAuthIdentityBinding;
use crate::server_record::binding::CallerField;

fn email(value: &str) -> FakeUsers {
    FakeUsers {
        email: Some(value.to_owned()),
    }
}

#[tokio::test]
async fn caller_principal_returns_the_user_id_without_a_lookup() {
    assert_eq!(
        caller_principal(&FakeUsers::default(), &worked_binding(), "user-1").await,
        Some("user-1".to_owned())
    );
    assert_eq!(
        caller_principal(&email("a@b.c"), &worked_binding(), "user-1").await,
        Some("user-1".to_owned())
    );
}

#[tokio::test]
async fn caller_principal_loads_the_active_email() {
    assert_eq!(
        caller_principal(&email("a@b.c"), &main_binding(), "user-1").await,
        Some("a@b.c".to_owned())
    );
    assert_eq!(
        caller_principal(&FakeUsers::default(), &main_binding(), "user-1").await,
        None
    );
}

#[test]
fn principals_match_casefolds_and_trims_email_claims() {
    let binding = main_binding();
    assert!(principals_match("a@b.c", "  A@B.C  ", &binding));
    assert!(principals_match("  a@b.c", "A@B.C", &binding));
    assert!(principals_match("stra\u{df}e", "STRASSE", &binding));
    assert!(!principals_match("a@b.c", "a@b.d", &binding));
}

#[test]
fn principals_match_casefolds_a_user_email_caller_for_any_claim() {
    let binding = MCPOAuthIdentityBinding {
        principal_claim: "sub".to_owned(),
        caller_field: CallerField::UserEmail,
        ..main_binding()
    };
    assert!(principals_match("User-1", "user-1", &binding));
}

#[test]
fn principals_match_compares_sub_and_user_id_exactly() {
    let binding = sub_binding();
    assert!(principals_match("user-1", "user-1", &binding));
    assert!(!principals_match("user-1", "User-1", &binding));
    assert!(!principals_match("user-1", " user-1 ", &binding));
}

#[test]
fn upstream_principal_returns_the_claim() {
    let fields = claims(&[("email", "\"a@b.c\""), ("email_verified", "true")]);
    assert_eq!(
        upstream_principal(&fields, &main_binding()).unwrap(),
        "a@b.c"
    );
}

#[test]
fn upstream_principal_rejects_a_missing_claim() {
    let rejection =
        upstream_principal(&claims(&[("email_verified", "true")]), &main_binding()).unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token has no usable 'email' claim"
    );
    assert_eq!(rejection.code, RejectionCode::BindingFailed);
}

#[test]
fn upstream_principal_rejects_an_empty_claim() {
    let rejection = upstream_principal(&claims(&[("email", "\"\"")]), &main_binding()).unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token has no usable 'email' claim"
    );
}

#[rstest]
#[case::number("5")]
#[case::boolean("true")]
#[case::null("null")]
#[case::array("[\"a@b.c\"]")]
#[case::object("{\"email\": \"a@b.c\"}")]
#[test]
fn upstream_principal_rejects_a_non_string_claim(#[case] value: &str) {
    let rejection = upstream_principal(&claims(&[("email", value)]), &main_binding()).unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token has no usable 'email' claim"
    );
}

#[rstest]
#[case::false_literal("false")]
#[case::true_string("\"true\"")]
#[case::number("1")]
#[case::null("null")]
#[test]
fn upstream_principal_requires_json_true_email_verified(#[case] value: &str) {
    let binding = main_binding();
    let message = "id_token email is not verified (email_verified is not true)";
    let rejection = upstream_principal(
        &claims(&[("email", "\"a@b.c\""), ("email_verified", value)]),
        &binding,
    )
    .unwrap_err();
    assert_eq!(rejection.description, message);
    let without_verified =
        upstream_principal(&claims(&[("email", "\"a@b.c\"")]), &binding).unwrap_err();
    assert_eq!(without_verified.description, message);
}

#[test]
fn upstream_principal_skips_the_verified_check_for_other_claims() {
    assert_eq!(
        upstream_principal(&claims(&[("sub", "\"user-1\"")]), &sub_binding()).unwrap(),
        "user-1"
    );
}

#[test]
fn upstream_principal_skips_the_verified_check_when_not_required() {
    let binding = MCPOAuthIdentityBinding {
        require_email_verified: false,
        ..main_binding()
    };
    assert_eq!(
        upstream_principal(&claims(&[("email", "\"a@b.c\"")]), &binding).unwrap(),
        "a@b.c"
    );
}

#![cfg(test)]

use rstest::rstest;

use crate::oauth_identity_binding::proof::{
    binding_proof, credential_binding_matches, current_binding_proof, proof_payload,
};
use crate::oauth_identity_binding::tests::support::{
    FakeUsers, PROOF_AUDIT, PROOF_CASEFOLD, PROOF_DEL, PROOF_DEL_TEXT, PROOF_MAIN, PROOF_NON_ASCII,
    PROOF_NON_ASCII_TEXT, PROOF_OTHER_SERVER, PROOF_OTHER_USER, PROOF_STALE_PRINCIPAL,
    PROOF_WORKED, audit_binding, main_binding, non_ascii_binding, worked_binding,
};

fn email(value: &str) -> FakeUsers {
    FakeUsers {
        email: Some(value.to_owned()),
    }
}

#[test]
fn writes_the_worked_example_text() {
    assert_eq!(
        proof_payload(&worked_binding(), "u1", "srv", "u1"),
        r#"["oidc-nonce-v1", "srv", "u1", "u1", {"audiences": ["x"], "caller_field": "user_id", "issuer": "https://i", "jwks_url": null, "mode": "enforce", "principal_claim": "email", "require_email_verified": true}]"#
    );
    assert_eq!(
        binding_proof(&worked_binding(), "u1", "srv", "u1"),
        PROOF_WORKED
    );
}

#[test]
fn hashes_ascii_ids_like_python() {
    assert_eq!(
        binding_proof(&main_binding(), "u1", "srv", "a@b.c"),
        PROOF_MAIN
    );
    assert_eq!(
        binding_proof(&main_binding(), "u2", "srv", "a@b.c"),
        PROOF_OTHER_USER
    );
    assert_eq!(
        binding_proof(&main_binding(), "u1", "srv-2", "a@b.c"),
        PROOF_OTHER_SERVER
    );
}

#[test]
fn escapes_non_ascii_and_astral_like_python() {
    let payload = proof_payload(&non_ascii_binding(), "u\u{e9}", "srv-\u{1f600}", "a@b.c");
    assert_eq!(payload, PROOF_NON_ASCII_TEXT);
    assert_eq!(
        binding_proof(&non_ascii_binding(), "u\u{e9}", "srv-\u{1f600}", "a@b.c"),
        PROOF_NON_ASCII
    );
}

#[test]
fn escapes_del_like_python() {
    let payload = proof_payload(&main_binding(), "u\u{7f}1", "srv", "a\u{7f}@b.c");
    assert_eq!(payload, PROOF_DEL_TEXT);
    assert_eq!(
        binding_proof(&main_binding(), "u\u{7f}1", "srv", "a\u{7f}@b.c"),
        PROOF_DEL
    );
}

#[test]
fn escapes_json_specials_like_python() {
    let user = "u\"\\\n\r\t\u{8}\u{c}1";
    let payload = proof_payload(&main_binding(), user, "srv", "a@b.c");
    assert!(payload.contains(r#""u\"\\\n\r\t\b\f1""#));
    assert_eq!(
        binding_proof(&main_binding(), user, "srv", "a@b.c"),
        "6a3e65755de3ee403a65f02bcc02294db4887a5d064499c3442634aeee93b7d0"
    );
}

#[test]
fn hashes_the_whole_binding() {
    assert_eq!(
        binding_proof(&audit_binding(), "u1", "srv", "a@b.c"),
        PROOF_AUDIT
    );
    assert_ne!(PROOF_AUDIT, PROOF_MAIN);
}

#[tokio::test]
async fn current_binding_proof_hashes_the_loaded_email() {
    assert_eq!(
        current_binding_proof(&email("a@b.c"), &main_binding(), "u1", "srv").await,
        Some(PROOF_MAIN.to_owned())
    );
    assert_eq!(
        current_binding_proof(&email("  A@B.C  "), &main_binding(), "u1", "srv").await,
        Some(PROOF_CASEFOLD.to_owned())
    );
}

#[tokio::test]
async fn current_binding_proof_is_none_without_an_email() {
    assert_eq!(
        current_binding_proof(&FakeUsers::default(), &main_binding(), "u1", "srv").await,
        None
    );
    assert_eq!(
        current_binding_proof(&email(""), &main_binding(), "u1", "srv").await,
        None
    );
}

#[tokio::test]
async fn current_binding_proof_uses_the_user_id_for_the_user_id_caller_field() {
    assert_eq!(
        current_binding_proof(&FakeUsers::default(), &worked_binding(), "u1", "srv").await,
        Some(PROOF_WORKED.to_owned())
    );
}

#[rstest]
#[case::other_user(PROOF_OTHER_USER)]
#[case::other_server(PROOF_OTHER_SERVER)]
#[case::stale_principal(PROOF_STALE_PRINCIPAL)]
#[case::audit(PROOF_AUDIT)]
#[case::casefold(PROOF_CASEFOLD)]
#[case::empty("")]
#[tokio::test]
async fn credential_binding_matches_accepts_only_the_current_proof(#[case] stored: &str) {
    let users = email("a@b.c");
    let binding = main_binding();
    assert!(credential_binding_matches(&users, &binding, "u1", "srv", Some(PROOF_MAIN)).await);
    assert!(
        !credential_binding_matches(&users, &binding, "u1", "srv", Some(stored)).await,
        "{stored}"
    );
    assert!(!credential_binding_matches(&users, &binding, "u1", "srv", None).await);
}

#[tokio::test]
async fn credential_binding_matches_is_false_without_a_caller_principal() {
    assert!(
        !credential_binding_matches(
            &FakeUsers::default(),
            &main_binding(),
            "u1",
            "srv",
            Some(PROOF_MAIN)
        )
        .await
    );
    assert!(
        !credential_binding_matches(&email(""), &main_binding(), "u1", "srv", Some(PROOF_MAIN))
            .await
    );
}

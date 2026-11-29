#![cfg(test)]

use secrecy::{ExposeSecret as _, SecretString};

use crate::oauth_identity_binding::refresh::{
    evaluate_refresh_ownership, load_stored_refresh_token,
};
use crate::oauth_identity_binding::tests::support::{
    FakeStore, FakeUsers, PROOF_MAIN, PROOF_OTHER_USER, main_binding, stored,
};
use crate::oauth_identity_binding::{
    MCPOAuthIdentityBinding, RefreshCheck, RefreshOwnership, Rejection, RejectionCode,
    StoredOAuthCredential,
};

const NO_USER: &str =
    "the request carries no resolvable LiteLLM user identity to bind the credential to";
const NOT_STORED: &str =
    "the presented refresh_token is not the caller's stored credential for this server";

fn presented(token: &str) -> RefreshOwnership {
    RefreshOwnership::Presented(SecretString::from(token))
}

fn email_user() -> FakeUsers {
    FakeUsers {
        email: Some("a@b.c".to_owned()),
    }
}

fn stored_credential() -> FakeStore {
    FakeStore {
        credential: Some(stored("rt-1", PROOF_MAIN)),
        error: None,
    }
}

async fn evaluate(
    users: &FakeUsers,
    store: &FakeStore,
    binding: &MCPOAuthIdentityBinding,
    user_id: Option<&str>,
    ownership: Option<&RefreshOwnership>,
) -> Result<String, Rejection> {
    let check = RefreshCheck {
        binding,
        user_id,
        server_id: "srv",
        ownership,
    };
    evaluate_refresh_ownership(store, users, &check).await
}

#[tokio::test]
async fn rejects_a_grant_without_any_ownership() {
    let rejection = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        Some("u1"),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        rejection.description,
        "refresh_token grant without an id_token carries no refresh token to prove ownership of"
    );
    assert_eq!(rejection.code, RejectionCode::BindingFailed);
}

#[tokio::test]
async fn rejects_a_proven_envelope_even_with_a_matching_credential() {
    let ownership = RefreshOwnership::Proven;
    let rejection = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(
        rejection.description,
        "an identity envelope alone does not prove upstream principal binding"
    );
}

#[tokio::test]
async fn rejects_a_presented_token_without_a_user() {
    let ownership = presented("rt-1");
    let rejection = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        None,
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NO_USER);
    let empty_ownership = presented("rt-1");
    let empty_rejection = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        Some(""),
        Some(&empty_ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(empty_rejection.description, NO_USER);
}

#[tokio::test]
async fn accepts_the_stored_token_and_proof() {
    let ownership = presented("rt-1");
    let proof = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap();
    assert_eq!(proof, PROOF_MAIN);
}

#[tokio::test]
async fn rejects_another_presented_token() {
    let ownership = presented("rt-2");
    let rejection = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn compares_the_presented_token_exactly() {
    let ownership = presented("RT-1");
    let rejection = evaluate(
        &email_user(),
        &stored_credential(),
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn compares_a_non_ascii_presented_token_normally() {
    let store = FakeStore {
        credential: Some(stored("rt-\u{e9}", PROOF_MAIN)),
        error: None,
    };
    let ownership = presented("rt-\u{e9}");
    let proof = evaluate(
        &email_user(),
        &store,
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap();
    assert_eq!(proof, PROOF_MAIN);
}

#[tokio::test]
async fn rejects_a_stale_stored_proof() {
    let store = FakeStore {
        credential: Some(stored("rt-1", PROOF_OTHER_USER)),
        error: None,
    };
    let ownership = presented("rt-1");
    let rejection = evaluate(
        &email_user(),
        &store,
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn rejects_a_stored_credential_without_a_proof() {
    let store = FakeStore {
        credential: Some(StoredOAuthCredential {
            refresh_token: Some(SecretString::from("rt-1")),
            identity_binding_proof: None,
        }),
        error: None,
    };
    let ownership = presented("rt-1");
    let rejection = evaluate(
        &email_user(),
        &store,
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn rejects_an_empty_stored_proof() {
    let store = FakeStore {
        credential: Some(stored("rt-1", "")),
        error: None,
    };
    let ownership = presented("rt-1");
    let rejection = evaluate(
        &email_user(),
        &store,
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn rejects_an_empty_stored_refresh_token() {
    let store = FakeStore {
        credential: Some(stored("", PROOF_MAIN)),
        error: None,
    };
    let ownership = presented("");
    let rejection = evaluate(
        &email_user(),
        &store,
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn rejects_a_missing_credential() {
    let ownership = presented("rt-1");
    let rejection = evaluate(
        &email_user(),
        &FakeStore::default(),
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn fails_closed_when_the_store_errors() {
    let store = FakeStore {
        credential: Some(stored("rt-1", PROOF_MAIN)),
        error: Some("database is down".to_owned()),
    };
    let ownership = presented("rt-1");
    let rejection = evaluate(
        &email_user(),
        &store,
        &main_binding(),
        Some("u1"),
        Some(&ownership),
    )
    .await
    .unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn load_stored_refresh_token_returns_the_proof_only_for_a_matching_credential() {
    let users = email_user();
    let binding = main_binding();
    let loaded = load_stored_refresh_token(&stored_credential(), &users, &binding, "u1", "srv")
        .await
        .unwrap();
    assert_eq!(loaded.binding_proof, PROOF_MAIN);
    assert_eq!(loaded.refresh_token.expose_secret(), "rt-1");
    let other = FakeStore {
        credential: Some(stored("rt-1", PROOF_OTHER_USER)),
        error: None,
    };
    let missing = load_stored_refresh_token(&other, &users, &binding, "u1", "srv").await;
    assert_eq!(missing.map(|token| token.binding_proof), None);
}

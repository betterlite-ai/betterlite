#![cfg(test)]

use rstest::rstest;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::oauth_token_resolution::{EnforceRequest, OauthBindingPort as _};
use http::StatusCode;
use secrecy::SecretString;

use crate::oauth_identity_binding::proof::binding_proof;
use crate::oauth_identity_binding::tests::support::{
    FakeBinder, FakeStore, FakeUsers, PROOF_MAIN, PROOF_OTHER_SERVER, PROOF_OTHER_USER, TOKEN_RSA,
    TOKEN_RSA_EMAIL_UNVERIFIED, TOKEN_RSA_EXPIRED, TOKEN_RSA_UNKNOWN_KID, audit_binding, binder,
    binding_with_mode, capture, jwks_document, main_binding, rsa_keys, server, stored, sub_binding,
};
use crate::oauth_identity_binding::{
    BindingDenied, BindingRequest, BindingValidator as _, EnforceCall, JsonFields,
    RefreshOwnership, RejectionCode,
};
use crate::server_record::MCPServer;
use crate::server_record::binding::BindingMode;

const NO_ID_TOKEN: &str =
    "the upstream token response carries no id_token to bind the credential to a principal";
const NO_USER: &str =
    "the request carries no resolvable LiteLLM user identity to bind the credential to";
const NO_NONCE: &str = "id_token nonce does not match the authenticated authorization transaction";
const NO_CALLER: &str =
    "the LiteLLM user has no 'user_email' to compare the upstream principal against";
const MISMATCH: &str = "The browser account does not match the selected credential owner.";
const NOT_STORED: &str =
    "the presented refresh_token is not the caller's stored credential for this server";

struct Gate<'request> {
    server: &'request MCPServer,
    id_token: Option<&'request SecretString>,
    user_id: Option<&'request str>,
    grant_type: &'request str,
    ownership: Option<&'request RefreshOwnership>,
    expected_nonce: Option<&'request str>,
}

impl<'request> Gate<'request> {
    const fn auth_code(server: &'request MCPServer, id_token: &'request SecretString) -> Self {
        Self {
            server,
            id_token: Some(id_token),
            user_id: Some("u1"),
            grant_type: "authorization_code",
            ownership: None,
            expected_nonce: Some("nonce-1"),
        }
    }

    async fn run(&self, binder: &FakeBinder) -> Result<Option<String>, BindingDenied> {
        let call = EnforceCall {
            server: self.server,
            id_token: self.id_token,
            litellm_user_id: self.user_id,
            grant_type: self.grant_type,
            refresh_ownership: self.ownership,
            expected_nonce: self.expected_nonce,
        };
        binder.enforce_oauth_identity_binding(&call).await
    }
}

fn json_fields(entries: &[(&str, JsonValue)]) -> JsonFields {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn id_token_response(token: &str) -> SecretString {
    SecretString::from(token.to_owned())
}

fn binder_for(replies: Vec<Result<JsonValue, String>>, email: Option<&str>) -> FakeBinder {
    binder(
        replies,
        FakeUsers {
            email: email.map(str::to_owned),
        },
        FakeStore::default(),
    )
}

fn matching_binder() -> FakeBinder {
    binder_for(vec![Ok(jwks_document(&rsa_keys()))], Some("a@b.c"))
}

fn bound_server() -> MCPServer {
    server("srv", Some(main_binding()))
}

fn stored_binder() -> FakeBinder {
    binder(
        vec![],
        FakeUsers {
            email: Some("a@b.c".to_owned()),
        },
        FakeStore {
            credential: Some(stored("rt-1", PROOF_MAIN)),
            error: None,
        },
    )
}

#[tokio::test]
async fn does_nothing_without_a_binding() {
    let unbound = server("srv", None);
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Err("no fetch expected".to_owned())], Some("a@b.c"));
    let result = Gate::auth_code(&unbound, &response)
        .run(&binder)
        .await
        .unwrap();
    assert_eq!(result, None);
}

#[tokio::test]
async fn does_nothing_when_the_binding_is_disabled() {
    let unbound = server("srv", Some(binding_with_mode(BindingMode::Disabled)));
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Err("no fetch expected".to_owned())], Some("a@b.c"));
    let result = Gate::auth_code(&unbound, &response)
        .run(&binder)
        .await
        .unwrap();
    assert_eq!(result, None);
}

#[tokio::test]
async fn enforce_returns_the_proof_of_a_matching_identity() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let result = Gate::auth_code(&bound, &response)
        .run(&matching_binder())
        .await
        .unwrap();
    assert_eq!(result, Some(PROOF_MAIN.to_owned()));
}

#[tokio::test]
async fn the_proof_covers_the_server_id() {
    let other = server("srv-2", Some(main_binding()));
    let response = id_token_response(TOKEN_RSA);
    let result = Gate::auth_code(&other, &response)
        .run(&matching_binder())
        .await
        .unwrap();
    assert_eq!(result, Some(PROOF_OTHER_SERVER.to_owned()));
}

#[tokio::test]
async fn audit_returns_no_proof_even_when_the_check_passes() {
    let audited = server("srv", Some(audit_binding()));
    let response = id_token_response(TOKEN_RSA);
    let result = Gate::auth_code(&audited, &response)
        .run(&matching_binder())
        .await
        .unwrap();
    assert_eq!(result, None);
}

#[tokio::test]
async fn enforce_denies_a_different_account() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Ok(jwks_document(&rsa_keys()))], Some("other@b.c"));
    let denial = Gate::auth_code(&bound, &response)
        .run(&binder)
        .await
        .unwrap_err();
    assert_eq!(denial.code, RejectionCode::PrincipalMismatch);
    assert_eq!(denial.description, MISMATCH);
    assert_eq!(denial.server_id, "srv");
    assert_eq!(denial.status(), StatusCode::FORBIDDEN);
    assert_eq!(denial.detail().server_id, "srv");
}

#[tokio::test]
async fn audit_logs_and_allows_a_different_account() {
    let audited = server("srv", Some(audit_binding()));
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Ok(jwks_document(&rsa_keys()))], Some("other@b.c"));
    let (captured, _guard) = capture();
    let result = Gate::auth_code(&audited, &response)
        .run(&binder)
        .await
        .unwrap();
    assert_eq!(result, None);
    assert!(captured.text().contains(
        "oauth_identity_binding audit: server=srv user=u1 grant=authorization_code rejected=oauth_principal_mismatch (The browser account does not match the selected credential owner.)"
    ));
}

#[tokio::test]
async fn a_jwks_fetch_failure_is_a_binding_failure() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Err("connection refused".to_owned())], Some("a@b.c"));
    let rejection = Gate::auth_code(&bound, &response)
        .run(&binder)
        .await
        .unwrap_err();
    assert_eq!(rejection.code, RejectionCode::BindingFailed);
    assert_eq!(
        rejection.description,
        "could not fetch the issuer's JWKS: connection refused"
    );
}

#[tokio::test]
async fn an_expired_id_token_is_a_binding_failure() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA_EXPIRED);
    let rejection = Gate::auth_code(&bound, &response)
        .run(&matching_binder())
        .await
        .unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token validation failed: Signature has expired"
    );
    assert_eq!(rejection.code, RejectionCode::BindingFailed);
}

#[tokio::test]
async fn a_token_with_an_unknown_kid_is_a_binding_failure() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA_UNKNOWN_KID);
    let rejection = Gate::auth_code(&bound, &response)
        .run(&matching_binder())
        .await
        .unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token signing key (kid='missing') not found in the issuer's JWKS"
    );
}

#[tokio::test]
async fn an_absent_id_token_counts_as_missing() {
    let server = bound_server();
    let response = id_token_response("");
    let gate = Gate {
        id_token: None,
        grant_type: "client_credentials",
        expected_nonce: None,
        ..Gate::auth_code(&server, &response)
    };
    let rejection = gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(rejection.description, NO_ID_TOKEN);
}

#[tokio::test]
async fn an_empty_secret_id_token_counts_as_missing() {
    let server = bound_server();
    let id_token = id_token_response("");
    let gate = Gate {
        grant_type: "client_credentials",
        expected_nonce: None,
        ..Gate::auth_code(&server, &id_token)
    };
    let rejection = gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(rejection.description, NO_ID_TOKEN);
}

#[tokio::test]
async fn a_grant_without_an_id_token_that_is_not_a_refresh_is_rejected() {
    let server = bound_server();
    let response = id_token_response("");
    let gate = Gate {
        id_token: None,
        grant_type: "client_credentials",
        expected_nonce: None,
        ..Gate::auth_code(&server, &response)
    };
    let rejection = gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(rejection.description, NO_ID_TOKEN);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn a_missing_user_is_rejected_before_the_jwks_fetch(#[case] user_id: Option<&str>) {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Err("no fetch expected".to_owned())], Some("a@b.c"));
    let gate = Gate {
        user_id,
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = gate.run(&binder).await.unwrap_err();
    assert_eq!(rejection.description, NO_USER);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[case::other(Some("nonce-2"))]
#[tokio::test]
async fn the_nonce_must_match_the_expected_one(#[case] expected_nonce: Option<&str>) {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let gate = Gate {
        expected_nonce,
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(rejection.description, NO_NONCE);
    let matching_gate = Gate {
        expected_nonce: Some("nonce-1"),
        ..Gate::auth_code(&bound, &response)
    };
    assert_eq!(
        matching_gate.run(&matching_binder()).await.unwrap(),
        Some(PROOF_MAIN.to_owned())
    );
}

#[test]
fn a_non_ascii_nonce_compares_normally() {
    let binding = main_binding();
    let matching = json_fields(&[("nonce", JsonValue::String("nonce-\u{e9}".to_owned()))]);
    super::check_nonce(
        &binding,
        "authorization_code",
        Some("nonce-\u{e9}"),
        &matching,
    )
    .unwrap();
    let other = json_fields(&[("nonce", JsonValue::String("nonce-\u{fc}".to_owned()))]);
    let rejection =
        super::check_nonce(&binding, "authorization_code", Some("nonce-\u{e9}"), &other)
            .unwrap_err();
    assert_eq!(rejection.description, NO_NONCE);
}

#[tokio::test]
async fn audit_skips_the_nonce_without_an_expected_one() {
    let audited = server("srv", Some(audit_binding()));
    let response = id_token_response(TOKEN_RSA);
    let binder = matching_binder();
    let (captured, _guard) = capture();
    let gate = Gate {
        expected_nonce: None,
        ..Gate::auth_code(&audited, &response)
    };
    assert_eq!(gate.run(&binder).await.unwrap(), None);
    assert!(!captured.text().contains("rejected="));
}

#[tokio::test]
async fn audit_still_checks_a_recorded_nonce() {
    let audited = server("srv", Some(audit_binding()));
    let response = id_token_response(TOKEN_RSA);
    let binder = matching_binder();
    let (captured, _guard) = capture();
    let gate = Gate {
        expected_nonce: Some("nonce-2"),
        ..Gate::auth_code(&audited, &response)
    };
    assert_eq!(gate.run(&binder).await.unwrap(), None);
    assert!(captured.text().contains(NO_NONCE));
}

#[tokio::test]
async fn a_refresh_grant_skips_the_nonce() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let gate = Gate {
        grant_type: "refresh_token",
        expected_nonce: Some("nonce-2"),
        ..Gate::auth_code(&bound, &response)
    };
    assert_eq!(
        gate.run(&matching_binder()).await.unwrap(),
        Some(PROOF_MAIN.to_owned())
    );
}

#[tokio::test]
async fn a_refresh_grant_without_an_id_token_uses_the_stored_credential() {
    let bound = bound_server();
    let response = id_token_response("");
    let ownership = RefreshOwnership::Presented(SecretString::from("rt-1"));
    let gate = Gate {
        grant_type: "refresh_token",
        ownership: Some(&ownership),
        expected_nonce: None,
        ..Gate::auth_code(&bound, &response)
    };
    assert_eq!(
        gate.run(&stored_binder()).await.unwrap(),
        Some(PROOF_MAIN.to_owned())
    );
}

#[tokio::test]
async fn a_refresh_grant_with_another_token_is_rejected() {
    let bound = bound_server();
    let response = id_token_response("");
    let ownership = RefreshOwnership::Presented(SecretString::from("rt-2"));
    let gate = Gate {
        grant_type: "refresh_token",
        ownership: Some(&ownership),
        expected_nonce: None,
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = gate.run(&stored_binder()).await.unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn a_refresh_grant_with_a_proven_envelope_is_rejected() {
    let bound = bound_server();
    let response = id_token_response("");
    let ownership = RefreshOwnership::Proven;
    let gate = Gate {
        grant_type: "refresh_token",
        ownership: Some(&ownership),
        expected_nonce: None,
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(
        rejection.description,
        "an identity envelope alone does not prove upstream principal binding"
    );
}

#[tokio::test]
async fn a_refresh_grant_without_ownership_is_rejected() {
    let bound = bound_server();
    let response = id_token_response("");
    let gate = Gate {
        grant_type: "refresh_token",
        expected_nonce: None,
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(
        rejection.description,
        "refresh_token grant without an id_token carries no refresh token to prove ownership of"
    );
}

#[tokio::test]
async fn a_refresh_grant_with_a_store_error_reads_as_not_stored() {
    let bound = bound_server();
    let response = id_token_response("");
    let binder = binder(
        vec![],
        FakeUsers {
            email: Some("a@b.c".to_owned()),
        },
        FakeStore {
            credential: Some(stored("rt-1", PROOF_MAIN)),
            error: Some("database is down".to_owned()),
        },
    );
    let ownership = RefreshOwnership::Presented(SecretString::from("rt-1"));
    let gate = Gate {
        grant_type: "refresh_token",
        ownership: Some(&ownership),
        expected_nonce: None,
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = gate.run(&binder).await.unwrap_err();
    assert_eq!(rejection.description, NOT_STORED);
}

#[tokio::test]
async fn a_user_id_caller_compares_exactly_with_the_subject() {
    let bound = server("srv", Some(sub_binding()));
    let response = id_token_response(TOKEN_RSA);
    let gate = Gate {
        user_id: Some("user-1"),
        ..Gate::auth_code(&bound, &response)
    };
    assert_eq!(
        gate.run(&matching_binder()).await.unwrap(),
        Some(binding_proof(&sub_binding(), "user-1", "srv", "user-1"))
    );
    let other_gate = Gate {
        user_id: Some("u1"),
        ..Gate::auth_code(&bound, &response)
    };
    let rejection = other_gate.run(&matching_binder()).await.unwrap_err();
    assert_eq!(rejection.code, RejectionCode::PrincipalMismatch);
}

#[tokio::test]
async fn the_email_caller_is_trimmed_and_case_folded() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Ok(jwks_document(&rsa_keys()))], Some(" A@B.C "));
    let result = Gate::auth_code(&bound, &response)
        .run(&binder)
        .await
        .unwrap();
    assert_eq!(
        result,
        Some(binding_proof(&main_binding(), "u1", "srv", " A@B.C "))
    );
}

#[tokio::test]
async fn an_unverified_email_is_a_binding_failure() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA_EMAIL_UNVERIFIED);
    let rejection = Gate::auth_code(&bound, &response)
        .run(&matching_binder())
        .await
        .unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token email is not verified (email_verified is not true)"
    );
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn a_caller_without_an_email_is_rejected(#[case] email: Option<&str>) {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let binder = binder_for(vec![Ok(jwks_document(&rsa_keys()))], email);
    let rejection = Gate::auth_code(&bound, &response)
        .run(&binder)
        .await
        .unwrap_err();
    assert_eq!(rejection.description, NO_CALLER);
}

#[tokio::test]
async fn validate_passes_no_nonce() {
    let bound = bound_server();
    let response = id_token_response(TOKEN_RSA);
    let binder = matching_binder();
    let request = BindingRequest {
        server: &bound,
        id_token: Some(&response),
        litellm_user_id: Some("u1"),
        grant_type: "refresh_token",
        refresh_ownership: None,
    };
    assert_eq!(
        binder.validate(&request).await.unwrap(),
        Some(PROOF_MAIN.to_owned())
    );
    let code_request = BindingRequest {
        grant_type: "authorization_code",
        ..request
    };
    let denial = binder.validate(&code_request).await.unwrap_err();
    assert_eq!(denial.description, NO_NONCE);
}

#[tokio::test]
async fn the_port_enforce_maps_the_request_fields() {
    let bound = bound_server();
    let response = json_fields(&[("id_token", JsonValue::String(TOKEN_RSA.to_owned()))]);
    let binder = matching_binder();
    let request = EnforceRequest {
        server: &bound,
        token_response: &response,
        user_id: Some("u1"),
        grant_type: "refresh_token",
        ownership: None,
    };
    assert_eq!(
        binder.enforce(&request).await.unwrap(),
        Some(PROOF_MAIN.to_owned())
    );
    let ownership = RefreshOwnership::Presented(SecretString::from("rt-1"));
    let empty = JsonFields::new();
    let stored_request = EnforceRequest {
        server: &bound,
        token_response: &empty,
        user_id: Some("u1"),
        grant_type: "refresh_token",
        ownership: Some(&ownership),
    };
    assert_eq!(
        stored_binder().enforce(&stored_request).await.unwrap(),
        Some(PROOF_MAIN.to_owned())
    );
}

#[tokio::test]
async fn the_port_enforce_rejects_an_empty_id_token() {
    let bound = bound_server();
    let binder = matching_binder();
    let empty_id_token = json_fields(&[("id_token", JsonValue::String(String::new()))]);
    let missing_token_request = EnforceRequest {
        server: &bound,
        token_response: &empty_id_token,
        user_id: Some("u1"),
        grant_type: "authorization_code",
        ownership: None,
    };
    assert_eq!(
        binder
            .enforce(&missing_token_request)
            .await
            .unwrap_err()
            .description,
        NO_ID_TOKEN
    );
}

#[tokio::test]
async fn proof_matches_compares_the_current_proof() {
    let binder = matching_binder();
    let bound = bound_server();
    assert!(binder.proof_matches(&bound, "u1", Some(PROOF_MAIN)).await);
    assert!(
        !binder
            .proof_matches(&bound, "u1", Some(PROOF_OTHER_USER))
            .await
    );
    assert!(!binder.proof_matches(&bound, "u1", None).await);
    assert!(!binder.proof_matches(&bound, "u1", Some("")).await);
    let other = server("srv-2", Some(main_binding()));
    assert!(
        binder
            .proof_matches(&other, "u1", Some(PROOF_OTHER_SERVER))
            .await
    );
    assert!(!binder.proof_matches(&other, "u1", Some(PROOF_MAIN)).await);
    let unbound = server("srv", None);
    assert!(!binder.proof_matches(&unbound, "u1", Some(PROOF_MAIN)).await);
}

#![cfg(test)]

use betterlite_auth::admitted_key::key_identity;
use betterlite_mcp::envelope::models::SubjectType;
use betterlite_models::key_digest::hashing::hash_token;

use crate::mcp::request_admission::tests::{
    admit, challenge_of, envelope_for, harness, http_failure, is_anonymous, proxy_failure,
    recorded, session_bearer, www_authenticate,
};
use crate::mcp::request_admission::{AuthFailure, RequestAdmissionError};

const BRIDGE: &str = r#"{"server_id":"srv-bridge","name":"github","alias":"github","transport":"http","auth_type":"oauth_delegate","dcr_bridge":true}"#;
const PASSTHROUGH: &str =
    r#"{"server_id":"srv-pt","name":"pt","transport":"http","auth_type":"true_passthrough"}"#;

#[tokio::test]
async fn well_known_route_skips_authentication() {
    let harness = harness(&[]);
    let admitted = admit(
        &harness,
        &[
            ("authorization", "Bearer sk-test"),
            ("x-litellm-api-key", "sk-test"),
        ],
        "/.well-known/oauth-protected-resource/mcp",
    )
    .await
    .unwrap();
    assert!(is_anonymous(&admitted.auth));
    assert!(recorded(&harness.calls).is_empty());
    assert_eq!(
        admitted
            .oauth2_headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer sk-test")
    );
}

#[tokio::test]
async fn well_known_route_scrubs_a_session_bearer() {
    let harness = harness(&[]);
    let authorization = session_bearer();
    let admitted = admit(
        &harness,
        &[("authorization", &authorization)],
        "/.well-known/oauth-protected-resource/mcp",
    )
    .await
    .unwrap();
    assert!(is_anonymous(&admitted.auth));
    assert!(admitted.oauth2_headers.is_empty());
    assert!(admitted.raw_headers.is_empty());
}

#[tokio::test]
async fn explicit_key_authenticates_with_a_bearer_prefix() {
    let harness = harness(&[]);
    let admitted = admit(&harness, &[("x-litellm-api-key", "Bearer sk-test")], "/mcp")
        .await
        .unwrap();
    assert_eq!(key_identity(&admitted.auth).user_id, Some("test-user"));
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer sk-test"]);
}

#[tokio::test]
async fn explicit_key_empty_value_still_authenticates() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(401));
    let error = admit(&harness, &[("x-litellm-api-key", "")], "/mcp")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 401, .. })
    ));
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer "]);
}

#[tokio::test]
async fn explicit_key_failure_is_not_caught() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(401));
    let error = admit(
        &harness,
        &[
            ("x-litellm-api-key", "sk-bad"),
            ("authorization", "Bearer sk-real"),
        ],
        "/mcp",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 401, .. })
    ));
}

#[tokio::test]
async fn dual_credential_authenticates_then_injects() {
    let harness = harness(&[BRIDGE]);
    let token = envelope_for(SubjectType::KeyHash, &hash_token("sk-test"));
    let authorization = format!("Bearer {token}");
    let admitted = admit(
        &harness,
        &[
            ("x-litellm-api-key", "Bearer sk-test"),
            ("authorization", &authorization),
        ],
        "/mcp/github",
    )
    .await
    .unwrap();
    assert_eq!(key_identity(&admitted.auth).user_id, Some("test-user"));
    assert_eq!(
        recorded(&harness.calls),
        vec!["auth:Bearer sk-test", "pre_db"]
    );
    let injected = admitted
        .mcp_server_auth_headers
        .get("github")
        .and_then(|headers| headers.get("Authorization"))
        .map(String::as_str);
    assert_eq!(injected, Some("Bearer upstream-token"));
    assert!(admitted.oauth2_headers.is_empty());
}

#[tokio::test]
async fn dual_credential_bad_key_fails_before_the_envelope() {
    let mut harness = harness(&[BRIDGE]);
    harness.master_key = None;
    harness.auth.result = Err(http_failure(401));
    let token = envelope_for(SubjectType::KeyHash, &hash_token("sk-test"));
    let authorization = format!("Bearer {token}");
    let error = admit(
        &harness,
        &[
            ("x-litellm-api-key", "Bearer sk-test"),
            ("authorization", &authorization),
        ],
        "/mcp/github",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 401, .. })
    ));
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer sk-test"]);
}

#[tokio::test]
async fn passthrough_route_admits_anonymous() {
    let harness = harness(&[PASSTHROUGH]);
    let admitted = admit(&harness, &[], "/mcp/pt").await.unwrap();
    assert!(is_anonymous(&admitted.auth));
    assert!(recorded(&harness.calls).is_empty());
}

#[tokio::test]
async fn plain_key_returns_the_mcp_servers_and_deprecated_header() {
    let harness = harness(&[]);
    let admitted = admit(
        &harness,
        &[
            ("x-mcp-servers", "github, gitlab"),
            ("x-mcp-auth", "custom-token"),
        ],
        "/mcp",
    )
    .await
    .unwrap();
    assert_eq!(
        admitted.mcp_servers,
        Some(vec![String::from("github"), String::from("gitlab")])
    );
    assert_eq!(admitted.mcp_auth_header.as_deref(), Some("custom-token"));
}

#[tokio::test]
async fn bridge_target_without_client_credentials_admits_anonymous() {
    let harness = harness(&[BRIDGE]);
    let admitted = admit(&harness, &[], "/mcp/github").await.unwrap();
    assert!(is_anonymous(&admitted.auth));
    assert!(recorded(&harness.calls).is_empty());
}

#[tokio::test]
async fn bridge_target_with_a_client_header_falls_through() {
    let mut harness = harness(&[BRIDGE]);
    harness.auth.result = Err(http_failure(401));
    let error = admit(
        &harness,
        &[("x-mcp-github-authorization", "Bearer upstream")],
        "/mcp/github",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 401, .. })
    ));
    assert_eq!(recorded(&harness.calls), vec!["auth:"]);
}

#[tokio::test]
async fn bridge_target_with_the_deprecated_auth_header_falls_through() {
    let mut harness = harness(&[BRIDGE]);
    harness.auth.result = Err(http_failure(401));
    let error = admit(
        &harness,
        &[("x-mcp-auth", "Bearer upstream")],
        "/mcp/github",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 401, .. })
    ));
    assert_eq!(recorded(&harness.calls), vec!["auth:"]);
}

#[tokio::test]
async fn bridge_authorization_envelope_delegates() {
    let harness = harness(&[BRIDGE]);
    let token = envelope_for(SubjectType::UserId, "test-user");
    let authorization = format!("Bearer {token}");
    let admitted = admit(
        &harness,
        &[("authorization", &authorization)],
        "/mcp/github",
    )
    .await
    .unwrap();
    assert_eq!(key_identity(&admitted.auth).user_id, Some("test-user"));
    assert_eq!(
        recorded(&harness.calls),
        vec!["pre_db", "user:test-user:false", "route", "common"]
    );
    let injected = admitted
        .mcp_server_auth_headers
        .get("github")
        .and_then(|headers| headers.get("Authorization"))
        .map(String::as_str);
    assert_eq!(injected, Some("Bearer upstream-token"));
    assert!(admitted.oauth2_headers.is_empty());
    assert!(admitted.raw_headers.is_empty());
}

#[tokio::test]
async fn bridge_authorization_plain_key_authenticates() {
    let harness = harness(&[BRIDGE]);
    let admitted = admit(
        &harness,
        &[("authorization", "Bearer sk-test")],
        "/mcp/github",
    )
    .await
    .unwrap();
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer sk-test"]);
    assert!(admitted.mcp_server_auth_headers.is_empty());
}

#[tokio::test]
async fn session_bearer_admits_the_live_user() {
    let harness = harness(&[]);
    let authorization = session_bearer();
    let admitted = admit(&harness, &[("authorization", &authorization)], "/mcp")
        .await
        .unwrap();
    assert_eq!(key_identity(&admitted.auth).user_id, Some("test-user"));
    assert_eq!(
        recorded(&harness.calls),
        vec!["pre_db", "user:test-user:false", "route", "common"]
    );
    assert!(admitted.oauth2_headers.is_empty());
    assert!(admitted.raw_headers.is_empty());
}

#[tokio::test]
async fn oauth2_bearer_falls_back_with_the_bearer() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(401));
    let error = admit(&harness, &[("authorization", "Bearer sk-real")], "/mcp")
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(www_authenticate(&challenge).contains("invalid_token"));
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer sk-real"]);
}

#[tokio::test]
async fn plain_key_falls_back_without_a_bearer() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(401));
    let error = admit(&harness, &[], "/mcp").await.unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(!www_authenticate(&challenge).contains("invalid_token"));
    assert_eq!(recorded(&harness.calls), vec!["auth:"]);
}

#[tokio::test]
async fn unclassified_failure_propagates() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(AuthFailure::Unclassified(String::from("boom")));
    let error = admit(&harness, &[], "/mcp").await.unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Unclassified(message)) if message == "boom"
    ));
}

#[tokio::test]
async fn non_401_failure_is_not_caught_by_the_fallback() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(500));
    let error = admit(&harness, &[("authorization", "Bearer sk-real")], "/mcp")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 500, .. })
    ));
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer sk-real"]);
}

#[tokio::test]
async fn proxy_401_is_caught_by_the_fallback() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(proxy_failure("401"));
    let error = admit(&harness, &[("authorization", "Bearer sk-real")], "/mcp")
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(www_authenticate(&challenge).contains("invalid_token"));
}

#[tokio::test]
async fn duplicate_authorization_is_a_400() {
    let harness = harness(&[]);
    let error = admit(
        &harness,
        &[
            ("authorization", "Bearer one"),
            ("authorization", "Bearer two"),
        ],
        "/mcp",
    )
    .await
    .unwrap_err();
    assert!(matches!(error, RequestAdmissionError::Headers(_)));
}

#[tokio::test]
async fn session_admitted_subject_drops_every_gateway_credential() {
    let harness = harness(&[]);
    let authorization = session_bearer();
    let envelope = envelope_for(SubjectType::UserId, "test-user");
    let server_header = envelope.as_str();
    let admitted = admit(
        &harness,
        &[
            ("authorization", &authorization),
            ("x-mcp-auth", &envelope),
            ("x-mcp-github-authorization", server_header),
            ("x-login", "keep"),
        ],
        "/mcp",
    )
    .await
    .unwrap();
    assert!(admitted.oauth2_headers.is_empty());
    assert!(admitted.mcp_auth_header.is_none());
    assert!(admitted.mcp_server_auth_headers.is_empty());
    assert_eq!(
        admitted.raw_headers,
        vec![("x-login".to_owned(), "keep".to_owned())]
    );
}

#[tokio::test]
async fn legitimate_token_survives_the_scrub() {
    let harness = harness(&[]);
    let admitted = admit(
        &harness,
        &[("authorization", "Bearer sk-real"), ("x-login", "keep")],
        "/mcp",
    )
    .await
    .unwrap();
    assert_eq!(
        admitted
            .oauth2_headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer sk-real")
    );
    assert!(
        admitted
            .raw_headers
            .iter()
            .any(|(name, value)| name == "authorization" && value == "Bearer sk-real")
    );
    assert!(
        admitted
            .raw_headers
            .iter()
            .any(|(name, value)| name == "x-login" && value == "keep")
    );
}

#[tokio::test]
async fn admitted_debug_redacts_credentials() {
    let harness = harness(&[]);
    let admitted = admit(
        &harness,
        &[
            ("x-litellm-api-key", "Bearer sk-test"),
            ("x-mcp-auth", "mcp-secret"),
            ("x-mcp-github-authorization", "Bearer upstream-secret"),
        ],
        "/mcp",
    )
    .await
    .unwrap();
    let rendered = format!("{admitted:?}");
    assert!(rendered.contains("[REDACTED]"));
    assert!(!rendered.contains("sk-test"));
    assert!(!rendered.contains("mcp-secret"));
    assert!(!rendered.contains("upstream-secret"));
}

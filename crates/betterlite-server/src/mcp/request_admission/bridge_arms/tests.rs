#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::ReadFault;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::envelope::models::SubjectType;
use betterlite_models::key_digest::hashing::hash_token;
use rstest::rstest;
use secrecy::SecretString;

use crate::mcp::live_admission::AdmissionRejection;
use crate::mcp::request_admission::ExplicitCredential;
use crate::mcp::request_admission::bridge_arms::{
    BridgeArms as _, PrincipalMismatchDetail, inject,
};
use crate::mcp::request_admission::tests::{
    ArmFixture, GateScript, KeyScript, MASTER_KEY, bridge_selection, challenge_of, envelope_for,
    harness, http_failure, key_auth, proxy_failure, recorded, server,
};
use crate::mcp::request_admission::{AuthFailure, RequestAdmissionError};

const BRIDGE: &str = r#"{"server_id":"srv-bridge","name":"bridge","alias":"github","transport":"http","auth_type":"oauth_delegate","dcr_bridge":true}"#;
const ALIASED: &str = r#"{"server_id":"srv-bridge","name":"bridge","alias":"gh","server_name":"other","transport":"http","auth_type":"oauth_delegate","dcr_bridge":true}"#;
const NAMED: &str = r#"{"server_id":"srv-bridge","name":"bridge","server_name":"other","transport":"http","auth_type":"oauth_delegate","dcr_bridge":true}"#;
const NAMELESS: &str = r#"{"server_id":"srv-bridge","name":"bridge","transport":"http","auth_type":"oauth_delegate","dcr_bridge":true}"#;

#[rstest]
#[case(None)]
#[case(Some(""))]
#[tokio::test]
async fn bridge_missing_master_key_is_500(#[case] master_key: Option<&str>) {
    let mut harness = harness(&[]);
    harness.master_key = master_key.map(|key| SecretString::from(key.to_owned()));
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .open_envelope(
            &ctx,
            &target.server,
            &target.requested_name,
            "Bearer llm_env_garbage",
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Http { status: 500, .. }
    ));
    assert!(recorded(&harness.calls).is_empty());
}

#[tokio::test]
async fn bridge_pre_db_gate_runs_before_the_envelope() {
    let mut harness = harness(&[]);
    harness.gates.pre_db = GateScript::Rejected;
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .open_envelope(
            &ctx,
            &target.server,
            &target.requested_name,
            "not-an-envelope",
        )
        .await
        .unwrap_err();
    assert!(matches!(error, RequestAdmissionError::Live(_)));
    assert_eq!(recorded(&harness.calls), vec!["pre_db"]);
}

#[rstest]
#[case("Bearer llm_env_garbage")]
#[case("Bearer sk-test")]
#[tokio::test]
async fn bridge_invalid_envelope_challenges(#[case] authorization: &str) {
    let harness = harness(&[]);
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .open_envelope(&ctx, &target.server, &target.requested_name, authorization)
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert_eq!(
        challenge.detail,
        JsonValue::String(String::from("Invalid or expired credential"))
    );
}

#[tokio::test]
async fn bridge_delegate_reloads_and_injects() {
    let harness = harness(&[]);
    let token = envelope_for(SubjectType::UserId, "test-user");
    let target = bridge_selection(BRIDGE, "github");
    let mut fixture = ArmFixture::empty();
    fixture.server_headers = BTreeMap::from([(
        String::from("github"),
        BTreeMap::from([(String::from("Authorization"), String::from("Bearer caller"))]),
    )]);
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let (auth, headers) = harness
        .admission()
        .admit_delegate(&ctx, &target, &token)
        .await
        .unwrap();
    assert_eq!(key_identity(&auth).user_id, Some("test-user"));
    assert_eq!(
        headers["github"]["Authorization"], "Bearer upstream-token",
        "the injected token overwrites the caller-supplied alias header"
    );
    assert_eq!(
        recorded(&harness.calls),
        vec!["pre_db", "user:test-user:false", "route", "common"]
    );
}

#[tokio::test]
async fn bridge_delegate_key_hash_reloads_the_key() {
    let mut harness = harness(&[]);
    harness.store.key = key_auth(r#"{"user_id":"key-owner"}"#);
    let token = envelope_for(SubjectType::KeyHash, "key-hash-1");
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let (auth, _headers) = harness
        .admission()
        .admit_delegate(&ctx, &target, &token)
        .await
        .unwrap();
    assert_eq!(key_identity(&auth).user_id, Some("key-owner"));
    assert!(recorded(&harness.calls).contains(&String::from("key:key-hash-1:false")));
}

#[tokio::test]
async fn bridge_delegate_user_reload_failure_stays_a_reload_error() {
    let mut harness = harness(&[]);
    harness.users.fault = Some(ReadFault::Refused);
    let token = envelope_for(SubjectType::UserId, "test-user");
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .admit_delegate(&ctx, &target, &token)
        .await
        .unwrap_err();
    assert!(matches!(error, RequestAdmissionError::Reload(_)));
    assert_eq!(
        recorded(&harness.calls),
        vec!["pre_db", "user:test-user:false"]
    );
}

#[tokio::test]
async fn bridge_delegate_refused_key_reload_stays_a_live_401() {
    let mut harness = harness(&[]);
    harness.store.script = KeyScript::Refused;
    let token = envelope_for(SubjectType::KeyHash, "key-hash-1");
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .admit_delegate(&ctx, &target, &token)
        .await
        .unwrap_err();
    match error {
        RequestAdmissionError::Live(AdmissionRejection::Http { status, .. }) => {
            assert_eq!(status, 401);
        }
        other @ RequestAdmissionError::Headers(_)
        | other @ RequestAdmissionError::Auth(_)
        | other @ RequestAdmissionError::Live(_)
        | other @ RequestAdmissionError::Reload(_)
        | other @ RequestAdmissionError::Http { .. }
        | other @ RequestAdmissionError::Challenge(_)
        | other @ RequestAdmissionError::Anonymous(_) => {
            panic!("expected the live 401, got {other:?}")
        }
    }
}

#[tokio::test]
async fn bridge_delegate_routable_name_check_precedes_the_reload() {
    let mut harness = harness(&[]);
    harness.store.script = KeyScript::Other;
    let token = envelope_for(SubjectType::UserId, "test-user");
    let target = bridge_selection(NAMELESS, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .admit_delegate(&ctx, &target, &token)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Http { status: 500, .. }
    ));
    assert_eq!(recorded(&harness.calls), vec!["pre_db"]);
}

#[tokio::test]
async fn bridge_dual_credential_principal_mismatch_is_403() {
    let harness = harness(&[]);
    let token = envelope_for(SubjectType::KeyHash, &hash_token("sk-other"));
    let target = bridge_selection(BRIDGE, "github");
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let explicit = ExplicitCredential {
        auth: key_auth(r#"{"user_id":"test-user"}"#),
        token: String::from("sk-test"),
    };
    let error = harness
        .admission()
        .admit_dual_credential(&ctx, &target, &token, explicit)
        .await
        .unwrap_err();
    match error {
        RequestAdmissionError::Http { status, detail } => {
            assert_eq!(status, 403);
            let expected = PrincipalMismatchDetail {
                error: "oauth_principal_mismatch",
            };
            assert_eq!(detail, serde_json::to_value(expected).unwrap());
        }
        other @ RequestAdmissionError::Headers(_)
        | other @ RequestAdmissionError::Auth(_)
        | other @ RequestAdmissionError::Live(_)
        | other @ RequestAdmissionError::Reload(_)
        | other @ RequestAdmissionError::Challenge(_)
        | other @ RequestAdmissionError::Anonymous(_) => {
            panic!("expected the 403, got {other:?}")
        }
    }
}

#[tokio::test]
async fn bridge_dual_credential_injects_under_the_alias() {
    let harness = harness(&[]);
    let mut fixture = ArmFixture::empty();
    fixture.server_headers = BTreeMap::from([
        (
            String::from("gh"),
            BTreeMap::from([(String::from("Authorization"), String::from("Bearer caller"))]),
        ),
        (
            String::from("other"),
            BTreeMap::from([(String::from("X-Extra"), String::from("kept"))]),
        ),
    ]);
    let token = envelope_for(SubjectType::KeyHash, &hash_token("sk-test"));
    let target = bridge_selection(ALIASED, "github");
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let explicit = ExplicitCredential {
        auth: key_auth(r#"{"user_id":"test-user"}"#),
        token: String::from("sk-test"),
    };
    let (_auth, headers) = harness
        .admission()
        .admit_dual_credential(&ctx, &target, &token, explicit)
        .await
        .unwrap();
    assert_eq!(headers["gh"]["Authorization"], "Bearer upstream-token");
    assert_eq!(headers["other"]["X-Extra"], "kept");
}

#[tokio::test]
async fn bridge_inject_falls_back_to_the_server_name() {
    let headers = inject::<io::Error, io::Error>(
        &server(NAMED),
        &BTreeMap::new(),
        &SecretString::from("upstream"),
    )
    .unwrap();
    assert_eq!(headers["other"]["Authorization"], "upstream");
}

#[tokio::test]
async fn bridge_inject_without_a_routable_name_is_500() {
    let error = inject::<io::Error, io::Error>(
        &server(NAMELESS),
        &BTreeMap::new(),
        &SecretString::from("upstream"),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Http { status: 500, .. }
    ));
}

#[tokio::test]
async fn bridge_authorization_http_401_challenges() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(401));
    let mut fixture = ArmFixture::empty();
    fixture.litellm_api_key = String::from("Bearer sk-bad");
    let target = bridge_selection(BRIDGE, "github");
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .admit_authorization(&ctx, &target, "Bearer sk-bad")
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert_eq!(
        challenge.detail,
        JsonValue::String(String::from("Invalid or expired credential"))
    );
    assert_eq!(recorded(&harness.calls), vec!["auth:Bearer sk-bad"]);
}

#[tokio::test]
async fn bridge_authorization_proxy_401_challenges() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(proxy_failure("401"));
    let mut fixture = ArmFixture::empty();
    fixture.litellm_api_key = String::from("sk-bad");
    let target = bridge_selection(BRIDGE, "github");
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .admit_authorization(&ctx, &target, "Bearer sk-bad")
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
}

#[tokio::test]
async fn bridge_authorization_403_propagates() {
    let mut harness = harness(&[]);
    harness.auth.result = Err(http_failure(403));
    let target = bridge_selection(BRIDGE, "github");
    let ctx = ArmFixture::empty().context(&harness.registry, "/mcp/github");
    let error = harness
        .admission()
        .admit_authorization(&ctx, &target, "Bearer sk-bad")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Auth(AuthFailure::Http { status: 403, .. })
    ));
}

#[tokio::test]
async fn bridge_authorization_success_keeps_the_old_headers() {
    let harness = harness(&[]);
    let mut fixture = ArmFixture::empty();
    fixture.server_headers = BTreeMap::from([(
        String::from("github"),
        BTreeMap::from([(String::from("Authorization"), String::from("Bearer caller"))]),
    )]);
    let target = bridge_selection(BRIDGE, "github");
    let ctx = fixture.context(&harness.registry, "/mcp/github");
    let (auth, headers) = harness
        .admission()
        .admit_authorization(&ctx, &target, "Bearer sk-test")
        .await
        .unwrap();
    assert_eq!(key_identity(&auth).user_id, Some("test-user"));
    assert_eq!(headers["github"]["Authorization"], "Bearer caller");
}

#[tokio::test]
async fn bridge_envelope_keys_are_cached_per_master_key() {
    let harness = harness(&[]);
    let admission = harness.admission();
    let key = SecretString::from(MASTER_KEY.to_owned());
    let first = admission.derived_keys.envelope(&key).await.unwrap();
    let second = admission.derived_keys.envelope(&key).await.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let other = SecretString::from(String::from("another-master-key-long-enough"));
    let third = admission.derived_keys.envelope(&other).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &third));
}

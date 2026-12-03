#![cfg(test)]

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::ReadFault;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_config::sections::mcp_bearer_credentials::defect::SigningConfigDefect;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use secrecy::SecretString;

use crate::mcp::live_admission::AdmissionRejection;
use crate::mcp::request_admission::RequestAdmissionError;
use crate::mcp::request_admission::tests::{
    ArmFixture, GateScript, challenge_of, harness, recorded, session_principal, session_token,
    www_authenticate,
};

#[rstest]
#[case(None)]
#[case(Some(""))]
#[tokio::test]
async fn session_missing_master_key_is_500(#[case] master_key: Option<&str>) {
    let mut h = harness(&[]);
    h.master_key = master_key.map(|key| SecretString::from(key.to_owned()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, "Bearer llm_session_x")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Http { status: 500, .. }
    ));
    assert!(recorded(&h.calls).is_empty());
}

#[tokio::test]
async fn session_pre_db_gate_runs_before_the_signing_keys() {
    let mut h = harness(&[]);
    h.gates.pre_db = GateScript::Rejected;
    h.signing = SigningConfig::Invalid(SigningConfigDefect::Malformed);
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, "Bearer llm_session_x")
        .await
        .unwrap_err();
    assert!(matches!(error, RequestAdmissionError::Live(_)));
    assert_eq!(recorded(&h.calls), vec!["pre_db"]);
}

#[tokio::test]
async fn session_invalid_signing_config_is_500() {
    let mut h = harness(&[]);
    h.signing = SigningConfig::Invalid(SigningConfigDefect::Malformed);
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, "Bearer llm_session_x")
        .await
        .unwrap_err();
    match error {
        RequestAdmissionError::Http { status, detail } => {
            assert_eq!(status, 500);
            assert_eq!(
                detail,
                JsonValue::String(String::from(
                    "Server misconfigured: mcp_session_token_signing is invalid"
                ))
            );
        }
        other => panic!("expected the signing 500, got {other:?}"),
    }
}

#[rstest]
#[case("Bearer llm_session_garbage")]
#[case("Bearer sk-test")]
#[tokio::test]
async fn session_invalid_bearer_challenges(#[case] authorization: &str) {
    let h = harness(&[]);
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, authorization)
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(www_authenticate(&challenge).contains("invalid_token"));
}

#[tokio::test]
async fn session_admits_the_live_user() {
    let h = harness(&[]);
    let authorization = format!("Bearer {}", session_token(&session_principal()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let auth = h
        .admission()
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap();
    assert_eq!(key_identity(&auth).user_id, Some("test-user"));
    assert_eq!(
        recorded(&h.calls),
        vec!["pre_db", "user:test-user:false", "route", "common"]
    );
}

#[tokio::test]
async fn session_reload_401_challenges() {
    let mut h = harness(&[]);
    h.users.fault = Some(ReadFault::Refused);
    let authorization = format!("Bearer {}", session_token(&session_principal()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap_err();
    assert_eq!(challenge_of(error).status, 401);
    assert_eq!(recorded(&h.calls), vec!["pre_db", "user:test-user:false"]);
}

#[tokio::test]
async fn session_reload_503_passes_through() {
    let mut h = harness(&[]);
    h.users.fault = Some(ReadFault::DatabaseUnavailable {
        message: String::from("database down"),
    });
    let authorization = format!("Bearer {}", session_token(&session_principal()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap_err();
    match error {
        RequestAdmissionError::Reload(error) => assert_eq!(error.status(), 503),
        other => panic!("expected the reload 503, got {other:?}"),
    }
}

#[tokio::test]
async fn session_live_policy_401_challenges() {
    let mut h = harness(&[]);
    h.gates.route = GateScript::Unclassified;
    let authorization = format!("Bearer {}", session_token(&session_principal()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(www_authenticate(&challenge).contains("invalid_token"));
}

#[tokio::test]
async fn session_live_policy_503_passes_through() {
    let mut h = harness(&[]);
    h.gates.common = GateScript::Outage;
    let authorization = format!("Bearer {}", session_token(&session_principal()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap_err();
    match error {
        RequestAdmissionError::Live(AdmissionRejection::Http { status, .. }) => {
            assert_eq!(status, 503);
        }
        other => panic!("expected the live 503, got {other:?}"),
    }
}

#[tokio::test]
async fn session_budget_failure_passes_through() {
    let mut h = harness(&[]);
    h.gates.route = GateScript::Budget;
    let authorization = format!("Bearer {}", session_token(&session_principal()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    let error = h
        .admission()
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap_err();
    match error {
        RequestAdmissionError::Live(AdmissionRejection::Http { status, .. }) => {
            assert_eq!(status, 429);
        }
        other => panic!("expected the budget status, got {other:?}"),
    }
}

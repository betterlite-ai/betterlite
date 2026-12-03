#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io;
use std::sync::Arc;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::ReadFault;
use betterlite_auth::auth_errors::conversion::AuthFailure as WrappedAuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_config::sections::mcp_bearer_credentials::defect::SigningConfigDefect;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use rstest::rstest;
use secrecy::SecretString;

use crate::mcp::live_admission::live_gates::mapping::GateRejection;
use crate::mcp::live_admission::{
    AdmissionGates, AdmissionRejection, AdmissionRequest, GateFailure,
};
use crate::mcp::request_admission::RequestAdmissionError;
use crate::mcp::request_admission::tests::{
    ArmFixture, GateScript, MASTER_KEY, challenge_of, harness, recorded, session_bearer,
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
    let authorization = session_bearer();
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
    let authorization = session_bearer();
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
    let authorization = session_bearer();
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
    let authorization = session_bearer();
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
    let authorization = session_bearer();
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
    let authorization = session_bearer();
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

// How the live gates wrap a credential they refused
#[derive(Clone, Copy)]
enum WrappedFailure {
    Http(u16),
    Proxy(&'static str),
}

struct WrappedGates {
    failure: WrappedFailure,
}

impl WrappedGates {
    fn rejected(&self) -> GateRejection {
        let failure = match self.failure {
            WrappedFailure::Http(status_code) => WrappedAuthFailure::Http {
                detail: String::from("credential rejected"),
                param: None,
                status_code,
                invalid_virtual_key: false,
            },
            WrappedFailure::Proxy(code) => WrappedAuthFailure::Proxy {
                exception: ProxyException::new(ProxyExceptionInit {
                    message: String::from("credential rejected"),
                    error_type: String::from("proxy_exception"),
                    param: None,
                    code: ExceptionCode::Text(code.to_owned()),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                }),
                invalid_virtual_key: false,
            },
        };
        GateRejection::Auth(Box::new(failure))
    }
}

impl AdmissionGates for WrappedGates {
    type Rejection = GateRejection;

    fn pre_db_read_checks(
        &self,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<GateRejection>>> + Send {
        ready(Ok(()))
    }

    fn route_allowed(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> Result<(), GateFailure<GateRejection>> {
        Err(GateFailure::Rejected(self.rejected()))
    }

    fn common_checks(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<GateRejection>>> + Send {
        ready(Ok(()))
    }
}

async fn wrapped_session_error(
    failure: WrappedFailure,
) -> RequestAdmissionError<io::Error, GateRejection> {
    let h = harness(&[]);
    let admission = h.admission_with(WrappedGates { failure });
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&h.registry, "/mcp");
    admission
        .admit_gateway_session(&ctx, &authorization)
        .await
        .unwrap_err()
}

#[tokio::test]
async fn session_wrapped_gate_401_challenges() {
    let error = wrapped_session_error(WrappedFailure::Http(401)).await;
    match error {
        RequestAdmissionError::Challenge(challenge) => {
            assert_eq!(challenge.status, 401);
            assert!(www_authenticate(&challenge).contains("invalid_token"));
        }
        other => panic!("expected the wrapped 401 challenge, got {other:?}"),
    }
}

#[tokio::test]
async fn session_wrapped_proxy_401_challenges() {
    let error = wrapped_session_error(WrappedFailure::Proxy("401")).await;
    assert!(matches!(error, RequestAdmissionError::Challenge(_)));
}

#[tokio::test]
async fn session_wrapped_gate_403_passes_through() {
    let error = wrapped_session_error(WrappedFailure::Http(403)).await;
    assert!(matches!(
        error,
        RequestAdmissionError::Live(AdmissionRejection::Gate(_))
    ));
}

#[tokio::test]
async fn session_wrapped_proxy_403_passes_through() {
    let error = wrapped_session_error(WrappedFailure::Proxy("403")).await;
    assert!(matches!(
        error,
        RequestAdmissionError::Live(AdmissionRejection::Gate(_))
    ));
}

#[tokio::test]
async fn session_keys_are_cached_per_master_key() {
    let h = harness(&[]);
    let admission = h.admission();
    let key = SecretString::from(MASTER_KEY.to_owned());
    let first = admission
        .derived_keys
        .session(&key, &SigningConfig::Absent)
        .await
        .unwrap();
    let second = admission
        .derived_keys
        .session(&key, &SigningConfig::Absent)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let other = SecretString::from(String::from("another-master-key-long-enough"));
    let third = admission
        .derived_keys
        .session(&other, &SigningConfig::Absent)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &third));
}

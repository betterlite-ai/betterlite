#![cfg(test)]
use self::adapters::pre_db_entry;
use crate::mcp::live_admission::gate_rejection::{GateRejection, map_common_failure};
use crate::mcp::live_admission::{GateFailure, testing::fault, testing::request};
use crate::state::{auth_request_policy::Slot, request_body_safety::Slot as SafetySlot};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_config::sections::{
    auth_request_policy::Settings as PolicySettings, request_body::Settings as BodySettings,
    request_body_safety::Settings as SafetySettings,
};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_faults::ErrorType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use bytes::Bytes;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;

#[rstest]
#[case::http(AuthFailure::Http { detail: "deny".to_owned(), param: Some("field".to_owned()), status_code: 418, invalid_virtual_key: true })]
#[case::model(AuthFailure::ModelAccessDenied { detail: "deny".to_owned(), internal_message: "private".to_owned(), status_code: 403 })]
fn rejection_is_unchanged(#[case] error: AuthFailure) {
    assert!(
        matches!(map_common_failure(CentralChecksError::Failure(Box::new(error.clone()))), GateFailure::Rejected(GateRejection::Auth(actual)) if *actual == error)
    );
}
#[test]
fn proxy_is_unchanged() {
    let init = ProxyExceptionInit {
        code: ExceptionCode::Status(409),
        message: "conflict".to_owned(),
        error_type: "conflict".to_owned(),
        param: None,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    };
    let proxy = ProxyException::new(init);
    assert!(
        matches!(map_common_failure(CentralChecksError::Proxy(Box::new(proxy.clone()))), GateFailure::Rejected(GateRejection::Auth(error)) if matches!(error.as_ref(), AuthFailure::Proxy { exception, .. } if exception == &proxy))
    );
}
#[rstest]
#[case::explicit(Some(422), 422)]
#[case::absent(None, 429)]
fn budget_status(#[case] budget_code: Option<u16>, #[case] expected: u16) {
    let error = AuthFailure::BudgetExceeded {
        message: "budget".to_owned(),
        status_code: budget_code,
        llm_provider: String::new(),
    };
    assert!(
        matches!(map_common_failure(CentralChecksError::Failure(Box::new(error))), GateFailure::BudgetExceeded { status, message } if status == expected && message == "budget")
    );
}
#[test]
fn outage_and_unclassified() {
    let database = AuthFailure::Database(fault(
        ErrorType::Other,
        Some(Box::new(fault(ErrorType::Connect, None))),
    ));
    assert!(
        matches!(map_common_failure(CentralChecksError::Failure(Box::new(database))), GateFailure::DatabaseUnavailable { message } if message == TRANSIENT_MESSAGE)
    );
    assert!(matches!(
        map_common_failure(CentralChecksError::Failure(Box::new(
            AuthFailure::Database(fault(ErrorType::Other, None))
        ))),
        GateFailure::Unclassified
    ));
    assert!(matches!(
        map_common_failure(CentralChecksError::other("ordinary".to_owned())),
        GateFailure::Unclassified
    ));
}
#[rstest]
#[case::decode_first(b"broken", 400)]
#[case::route_after_decode(b"{}", 403)]
#[tokio::test]
async fn decode_before_pre_db(#[case] bytes: &'static [u8], #[case] status: u16) {
    let settings = PolicySettings {
        allowed_ips: None,
        use_x_forwarded_for: false,
        max_request_size_mb: None,
        max_response_size_mb: None,
        allowed_routes: Some(Vec::new()),
    };
    let slot = Slot {
        settings: Arc::new(settings),
        body_safety: SafetySlot {
            settings: Arc::new(SafetySettings::default()),
        },
    };
    let mut input = request();
    input.body = Bytes::from_static(bytes);
    let error = pre_db_entry(
        &slot,
        &input,
        &BodySettings::default(),
        &ApiLimits::default(),
    )
    .await
    .unwrap_err();
    match error {
        GateFailure::Rejected(GateRejection::Body(body)) => assert_eq!(body.facts().status, status),
        GateFailure::Rejected(GateRejection::Auth(auth)) => assert!(
            matches!(*auth, AuthFailure::Proxy { exception, .. } if exception.code == status.to_string())
        ),
        other @ (GateFailure::BudgetExceeded { .. }
        | GateFailure::DatabaseUnavailable { .. }
        | GateFailure::Unclassified) => panic!("wrong error: {other:?}"),
    }
}
#[tokio::test]
async fn pre_db_accepts_safe_body() {
    let slot = Slot {
        settings: Arc::new(PolicySettings::default()),
        body_safety: SafetySlot {
            settings: Arc::new(SafetySettings::default()),
        },
    };
    pre_db_entry(
        &slot,
        &request(),
        &BodySettings::default(),
        &ApiLimits::default(),
    )
    .await
    .unwrap();
}

mod adapters;

#[tokio::test]
async fn decoder_limit_keeps_status_and_code() {
    let slot = Slot {
        settings: Arc::new(PolicySettings::default()),
        body_safety: SafetySlot {
            settings: Arc::new(SafetySettings::default()),
        },
    };
    let mut input = request();
    input.body = Bytes::from_static(b"{}");
    let limits = ApiLimits {
        max_json_bytes: 1,
        max_event_bytes: 1,
        max_items: 1,
    };
    let error = pre_db_entry(&slot, &input, &BodySettings::default(), &limits)
        .await
        .unwrap_err();
    let GateFailure::Rejected(GateRejection::Body(body)) = error else {
        panic!("the decoder rejection must survive");
    };
    assert_eq!(body.facts().status, 413);
    assert_eq!(body.facts().code, "request_too_large");
}

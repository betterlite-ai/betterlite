#![cfg(test)]
use super::super::{
    AdmissionRejection, GateFailure, INVALID_CREDENTIAL_DETAIL,
    testing::{key, request},
    tests::live,
};
use super::map_gate_failure;
use rstest::rstest;
use std::io::Error;

#[rstest]
#[case::success(false, false, vec!["route", "common"])]
#[case::route_failure(true, false, vec!["route"])]
#[case::common_failure(false, true, vec!["route", "common"])]
#[tokio::test]
async fn policy_order(#[case] route: bool, #[case] common: bool, #[case] order: Vec<&str>) {
    let mut admission = live();
    admission.gates.fail_route = route;
    admission.gates.fail_common = common;
    let mut admitted = key(r#"{"budget_reservation":{"id":"stale"}}"#).unwrap();
    assert!(format!("{admitted:?}").contains("budget_reservation: Some"));
    let result = admission
        .enforce_live_policy(&mut admitted, &request())
        .await;
    assert!(format!("{admitted:?}").contains("budget_reservation: None"));
    if route {
        assert!(
            matches!(result, Err(AdmissionRejection::Http { status: 401, detail }) if detail == INVALID_CREDENTIAL_DETAIL)
        );
    } else if common {
        assert!(
            matches!(result, Err(AdmissionRejection::Gate(error)) if error.to_string() == "common")
        );
    } else {
        result.unwrap();
    }
    assert_eq!(*admission.gates.calls.lock().unwrap(), order);
}
#[rstest]
#[case::budget(GateFailure::BudgetExceeded { status: 422, message: "budget".to_owned() }, 422, "budget")]
#[case::database(GateFailure::DatabaseUnavailable { message: "database".to_owned() }, 503, "database")]
#[case::other(GateFailure::Unclassified, 401, INVALID_CREDENTIAL_DETAIL)]
fn policy_http_mapping(
    #[case] failure: GateFailure<Error>,
    #[case] expected: u16,
    #[case] message: &str,
) {
    let mapped: AdmissionRejection<Error, Error> = map_gate_failure(failure);
    assert!(
        matches!(mapped, AdmissionRejection::Http { status, detail } if status == expected && detail == message)
    );
}
#[test]
fn policy_retains_rejection() {
    let mapped: AdmissionRejection<Error, Error> =
        map_gate_failure(GateFailure::Rejected(Error::other("untouched")));
    assert!(matches!(mapped, AdmissionRejection::Gate(error) if error.to_string() == "untouched"));
}

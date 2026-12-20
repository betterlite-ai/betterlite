use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{Fixture, body};

use super::super::row::{
    EXPIRED_CODE, EXPIRED_MESSAGE, ExpiredRow, LineError, ResultResponse, ResultRow, RowOutcome,
    line_error, line_response, response_body, result_line,
};

#[rstest]
#[case::a_client_error(400, "bad request", "invalid_request_error", "400", 400)]
#[case::the_largest_client_error(499, "bad request", "invalid_request_error", "499", 499)]
#[case::a_server_error(500, "bad request", "internal_server_error", "500", 500)]
#[case::an_unavailable_service(503, "bad request", "internal_server_error", "503", 503)]
#[case::no_deployments(400, "No deployments available", "invalid_request_error", "429", 429)]
#[case::no_healthy_deployment(
    500,
    "No healthy deployment available",
    "internal_server_error",
    "429",
    429
)]
#[case::tag_routing(
    400,
    "Not allowed to access model due to tags configuration",
    "invalid_request_error",
    "401",
    401
)]
fn batch_errors_name_their_class(
    #[case] status_code: i64,
    #[case] message: &str,
    #[case] expected_type: &str,
    #[case] expected_code: &str,
    #[case] expected_status: i64,
) {
    let fixture = Fixture::new(&[], None, &[], false);
    let envelope = fixture.batch_error(status_code, message);
    assert_eq!(envelope.status, expected_status);
    assert_eq!(envelope.error_type, expected_type);
    assert_eq!(envelope.param, None);
    assert_eq!(envelope.code, expected_code);
}

#[test]
fn a_router_answer_must_be_one_object() {
    let answer = body(r#"{"id":"chatcmpl-1"}"#);
    let object = response_body(&answer).expect("an object is accepted");
    assert_eq!(object, answer);
}

#[rstest]
#[case::nothing("null", "NoneType")]
#[case::a_boolean("true", "bool")]
#[case::an_integer("1", "int")]
#[case::a_float("1.5", "float")]
#[case::a_string("\"text\"", "str")]
#[case::a_list("[1]", "list")]
fn a_non_object_answer_names_its_type(#[case] text: &str, #[case] kind: &str) {
    let value = serde_json::from_str::<Json>(text).expect("the test value is JSON");
    let error = response_body(&value).expect_err("a non-object answer is refused");
    assert_eq!(error.error_type(), "TypeError");
    assert_eq!(
        error.to_string(),
        format!("Batch rows must return a single response object, got {kind}")
    );
}

#[test]
fn an_executed_row_is_a_response_and_an_expired_row_is_an_error() {
    let outcome = ResultRow::Outcome(RowOutcome {
        custom_id: "a".to_owned(),
        status_code: 200,
        body: body(r#"{"id":"chatcmpl-1"}"#),
        succeeded: true,
    });
    let response = line_response(&outcome).expect("an executed row answers with its response");
    assert_eq!(response.status_code, 200);
    assert_eq!(response.body, body(r#"{"id":"chatcmpl-1"}"#));
    assert_eq!(response.request_id.len(), "req_".len() + 24);
    let request_hex = response
        .request_id
        .strip_prefix("req_")
        .expect("the prefix");
    assert!(
        request_hex
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    );
    assert_eq!(line_error(&outcome), None);
    let expired = ResultRow::Expired(ExpiredRow {
        custom_id: "b".to_owned(),
    });
    assert_eq!(line_response(&expired), None);
    assert_eq!(
        line_error(&expired),
        Some(LineError {
            code: EXPIRED_CODE.to_owned(),
            message: EXPIRED_MESSAGE.to_owned(),
        })
    );
}

#[test]
fn the_result_line_names_its_row_and_draws_fresh_ids() {
    let outcome = ResultRow::Outcome(RowOutcome {
        custom_id: "a".to_owned(),
        status_code: 201,
        body: body("{}"),
        succeeded: false,
    });
    let line = result_line(&outcome);
    assert_eq!(line.custom_id, "a");
    assert_eq!(line.id.len(), "batch_req_".len() + 24);
    let line_hex = line.id.strip_prefix("batch_req_").expect("the prefix");
    assert!(
        line_hex
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    );
    let response: ResultResponse = line.response.expect("an outcome row carries a response");
    assert_eq!(response.status_code, 201);
    assert_eq!(response.body, body("{}"));
    assert_eq!(line.error, None);
    let expired = result_line(&ResultRow::Expired(ExpiredRow {
        custom_id: "b".to_owned(),
    }));
    assert_eq!(expired.response, None);
    assert_eq!(
        expired.error,
        Some(LineError {
            code: EXPIRED_CODE.to_owned(),
            message: EXPIRED_MESSAGE.to_owned(),
        })
    );
}

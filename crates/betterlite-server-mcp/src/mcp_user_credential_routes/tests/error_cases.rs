use std::convert::Infallible;

use axum::http::StatusCode;
use betterlite_db::mcp_user_credentials::types::CredentialError;

use crate::mcp::management_visibility::MISSING_USER_ID;
use crate::mcp_user_credential_routes::body::InputRefusal;
use crate::mcp_user_credential_routes::error::{HttpRefusal, UserCredentialRouteError};

type TestError = UserCredentialRouteError<Infallible, Infallible>;

#[test]
fn a_validation_refusal_reports_a_fastapi_validation_error() {
    let error = TestError::Input(InputRefusal::Validation(Vec::new()));
    let facts = error.facts();
    assert_eq!(facts.class_name, "RequestValidationError");
    assert_eq!(facts.status_code, Some(422));
    assert_eq!(facts.response_status_code, Some(422));
}

#[test]
fn an_unreadable_body_reports_an_http_exception() {
    let error = TestError::Input(InputRefusal::Unreadable);
    let facts = error.facts();
    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.status_code, Some(400));
}

#[test]
fn a_refusal_reports_its_detail_message() {
    let error = TestError::Refusal(HttpRefusal::new(StatusCode::BAD_REQUEST, MISSING_USER_ID));
    assert_eq!(error.to_string(), "User ID not found in token");
    let facts = error.facts();
    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.status_code, Some(400));
    assert_eq!(facts.message.as_deref(), Some("User ID not found in token"));
}

#[test]
fn an_internal_failure_reports_no_status() {
    let error = TestError::Store(CredentialError::MissingField { field: "test" });
    let facts = error.facts();
    assert_eq!(facts.class_name, "Exception");
    assert_eq!(facts.status_code, None);
    assert_eq!(facts.response_status_code, None);
}

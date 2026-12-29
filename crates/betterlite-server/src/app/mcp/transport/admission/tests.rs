#![cfg(test)]

use super::{AdmissionRejection, AuthFailure, Error, Failure, JsonValue, failure};

#[test]
fn live_rejection_preserves_status() {
    let source = AdmissionRejection::Http {
        status: 403,
        detail: "No access".to_owned(),
    };
    let Failure::Http(response) = failure(Error::Live(source)) else {
        panic!("expected an HTTP refusal")
    };
    assert_eq!(response.status, 403);
    assert_eq!(response.detail, "No access");
}

#[test]
fn keeps_authentication_headers() {
    let header = ("WWW-Authenticate".to_owned(), "Bearer".to_owned());
    let auth = AuthFailure::Http {
        status: 401,
        detail: JsonValue::String("Sign in".to_owned()),
        headers: vec![header.clone()],
    };
    let Failure::Http(response) = failure(Error::Auth(auth)) else {
        panic!("expected the authentication challenge")
    };
    assert_eq!(response.status, 401);
    assert_eq!(response.detail, "Sign in");
    assert_eq!(response.headers, [header]);
}

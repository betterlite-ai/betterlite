#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_auth::auth_errors::conversion::AuthFailure as GateAuth;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use super::{AdmissionRejection, AuthFailure, Error, Failure, GateRejection, JsonValue, failure};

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

#[test]
fn live_gate_body_rejection() {
    let gate = GateRejection::Body(RequestBodyError::InvalidJson);
    let Failure::Http(response) = failure(Error::Live(AdmissionRejection::Gate(gate))) else {
        panic!("expected an invalid body response")
    };
    assert_eq!(response.status, 400);
    assert_eq!(response.detail, RequestBodyError::InvalidJson.to_string());
    assert!(response.headers.is_empty());
}

#[test]
fn live_gate_proxy_challenge() {
    let header = ("WWW-Authenticate".to_owned(), "Bearer realm=mcp".to_owned());
    let exception = ProxyException::new(ProxyExceptionInit {
        message: "Sign in again".to_owned(),
        error_type: "authentication_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(401),
        headers: BTreeMap::from([header.clone()]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let gate = GateRejection::Auth(Box::new(GateAuth::Proxy {
        exception,
        invalid_virtual_key: false,
    }));
    let Failure::Proxy {
        code,
        message,
        headers,
    } = failure(Error::Live(AdmissionRejection::Gate(gate)))
    else {
        panic!("expected a proxy challenge")
    };
    assert_eq!(code.as_deref(), Some("401"));
    assert_eq!(message, "Sign in again");
    assert_eq!(headers, [header]);
}

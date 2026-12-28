#![cfg(test)]

use super::{Access, Denied, ModelAccessRejection, StageFailure, denial, rejection};
use axum::{body::Body, response::Response};
use betterlite_auth::auth_errors::conversion::{AuthFailure, ClientFailure, as_proxy_exception};
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_mcp::idp_token_exchange::DenialSource;
use betterlite_server_mcp::mcp::oauth_routes::ports::RequestParts;
use http::{HeaderMap, header};
use std::sync::Arc;

#[test]
fn subject_denial_preserves_database_cause_without_logging_it() {
    let cause = DbError {
        error_type: ErrorType::Connect,
        message: "private details".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    };
    let rejected = denial(AuthFailure::Database(cause.clone()));
    assert_eq!(rejected.database_cause, Some(cause));
    assert!(!rejected.reason.contains("private details"));
}

#[test]
fn subject_denial_preserves_http_status_without_logging_details() {
    let rejected = denial(AuthFailure::Http {
        detail: "private details".to_owned(),
        param: None,
        status_code: 502,
        invalid_virtual_key: false,
    });
    assert_eq!(rejected.source, DenialSource::Http { status: 502 });
    assert!(!rejected.reason.contains("private details"));
}

#[test]
fn only_browser_requests_can_borrow_a_bearer_from_the_cookie() {
    let access = Access {
        state: Arc::default(),
        current: || None,
    };
    let mut request = RequestParts {
        method: "POST".to_owned(),
        uri: "/introspect".parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    let key = "Bearer sk-session";
    let direct = access.request(&request, key, Body::empty()).unwrap();
    assert!(!direct.headers().contains_key(header::AUTHORIZATION));
    request.uri = "/docs/token".parse().unwrap();
    let anonymous = access.request(&request, "", Body::empty()).unwrap();
    assert!(!anonymous.headers().contains_key(header::AUTHORIZATION));
    let cookie = access.request(&request, key, Body::empty()).unwrap();
    assert_eq!(cookie.headers()[header::AUTHORIZATION], key);
    assert!(cookie.headers()[header::AUTHORIZATION].is_sensitive());
}

#[test]
fn route_auth_preserves_the_model_denial_exception() {
    let source = AuthFailure::ModelAccessDenied {
        detail: "access refused".to_owned(),
        internal_message: "private details".to_owned(),
        status_code: 403,
    };
    let ClientFailure::ModelAccessDenied(model) = as_proxy_exception(&source) else {
        panic!("expected a model denial");
    };
    let failed = StageFailure::ModelAccess(Box::new(ModelAccessRejection::Denied(Box::new(model))));
    let result = rejection(&Denied {
        response: Box::new(Response::new(Body::empty())),
        failure: Some(Box::new(failed)),
    });
    let public = as_proxy_exception(&result);
    assert_eq!(public.exception(), as_proxy_exception(&source).exception());
}

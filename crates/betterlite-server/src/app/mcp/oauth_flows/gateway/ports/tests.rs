#![cfg(test)]

use super::{Access, denial};
use axum::body::Body;
use betterlite_auth::auth_errors::conversion::AuthFailure;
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

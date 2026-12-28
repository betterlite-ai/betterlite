#![cfg(test)]

use super::{Access, denial, required_team, route::rejection, teams::database_fault};
use crate::app::mcp::state::McpState;
use crate::auth::{
    auth_model_patterns::ModelAccessRejection,
    failures::{StageFailure, stage_failure_response, unreadable_body_response},
};
use crate::routes::tests::{empty_config, state_for};
use crate::virtual_key_auth::Denied;
use axum::body::Body;
use betterlite_auth::auth_errors::conversion::{AuthFailure, ClientFailure, as_proxy_exception};
use betterlite_auth::{auth_read::table::AuthReadError, auth_team_lookup::ports::TeamStoreError};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_mcp::idp_token_exchange::DenialSource;
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth as _};
use http::{HeaderMap, HeaderValue, header};
use rstest::rstest;
use secrecy::SecretString;
use std::sync::Arc;

#[test]
fn only_required_team_failures_retain_a_database_cause() {
    let lookup = DenialSource::Proxy {
        code: "404".to_owned(),
    };
    let membership = DenialSource::Proxy {
        code: "403".to_owned(),
    };
    assert!(required_team(&lookup, None));
    assert!(required_team(&membership, Some("red")));
    assert!(!required_team(&membership, Some("")));
    assert!(!required_team(&membership, None));
    assert!(!required_team(&DenialSource::Plain, Some("red")));
}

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
    let read = AuthReadError::Lookup(DbLookupError::Database(cause.clone()));
    let failure = TeamStoreError::Read(Box::new(read));
    let rejected = denial(AuthFailure::Database(database_fault(&failure).unwrap()));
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
    let direct = access.request(&request, key, Body::empty(), None).unwrap();
    assert!(!direct.headers().contains_key(header::AUTHORIZATION));
    request.uri = "/docs/token".parse().unwrap();
    let anonymous = access.request(&request, "", Body::empty(), None).unwrap();
    assert!(!anonymous.headers().contains_key(header::AUTHORIZATION));
    let cookie = access.request(&request, key, Body::empty(), None).unwrap();
    assert_eq!(cookie.headers()[header::AUTHORIZATION], key);
    assert!(cookie.headers()[header::AUTHORIZATION].is_sensitive());
}

#[rstest]
#[case::stage(true)]
#[case::response_only(false)]
#[tokio::test]
async fn route_auth_preserves_the_model_denial_exception(#[case] with_stage: bool) {
    let source = AuthFailure::ModelAccessDenied {
        detail: "access refused".to_owned(),
        internal_message: "private details".to_owned(),
        status_code: 403,
    };
    let ClientFailure::ModelAccessDenied(model) = as_proxy_exception(&source) else {
        panic!("expected a model denial");
    };
    let failed = StageFailure::ModelAccess(Box::new(ModelAccessRejection::Denied(Box::new(model))));
    let result = rejection(Denied {
        response: Box::new(stage_failure_response(&failed)),
        failure: with_stage.then(|| Box::new(failed)),
    })
    .await;
    let public = as_proxy_exception(&result);
    assert_eq!(public.exception(), as_proxy_exception(&source).exception());
}

fn browser(endpoint: &str) -> RequestParts {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    RequestParts {
        method: "POST".to_owned(),
        uri: format!("/v1/mcp/server/oauth/docs/{endpoint}")
            .parse()
            .unwrap(),
        headers,
        client_ip: None,
    }
}

#[tokio::test]
async fn registration_keeps_the_scheme_when_given_an_extracted_key() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let mut request = browser("register");
    request.headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-master"),
    );
    area.oauth
        .route_auth
        .authenticate(&request, "sk-master", &RequestData::new())
        .await
        .unwrap();
}

#[rstest]
#[case::session("token", false, None, "Bearer sk-master", "Bearer sk-other")]
#[case::original("authorize", true, None, "Bearer sk-master", "Bearer sk-other")]
#[case::configured(
    "token",
    false,
    Some("X-LiteLLM-Api-Key"),
    "Bearer sk-other",
    "Bearer sk-master"
)]
#[tokio::test]
async fn browser_uses_the_selected_credential(
    #[case] endpoint: &str,
    #[case] original: bool,
    #[case] custom: Option<&str>,
    #[case] selected: &'static str,
    #[case] alternate: &'static str,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.sections.auth_headers.custom_key_header_name = custom.map(str::to_owned);
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let mut request = browser(endpoint);
    if original {
        request.method = "GET".to_owned();
        request
            .headers
            .insert(header::AUTHORIZATION, HeaderValue::from_static(selected));
    }
    request
        .headers
        .insert("x-litellm-api-key", HeaderValue::from_static(alternate));
    area.oauth
        .route_auth
        .authenticate(&request, selected, &RequestData::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn browser_rejects_an_alternate_key_alone_and_a_forbidden_form_field() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let auth = &area.oauth.route_auth;
    let mut request = browser("token");
    request.headers.insert(
        "x-litellm-api-key",
        HeaderValue::from_static("Bearer sk-master"),
    );
    auth.authenticate(&request, "", &RequestData::new())
        .await
        .unwrap_err();
    request.headers.remove("x-litellm-api-key");
    let data = serde_json::from_str(r#"{"model_list":"foo"}"#).unwrap();
    let failure = auth
        .authenticate(&request, "Bearer sk-master", &data)
        .await
        .unwrap_err();
    let public = as_proxy_exception(&failure);
    assert_eq!(public.exception().code, "401");
    assert!(public.exception().message.contains("model_list"));
}

#[tokio::test]
async fn final_status_survives_without_an_exception_or_json() {
    let result = rejection(Denied {
        response: Box::new(unreadable_body_response()),
        failure: None,
    })
    .await;
    assert_eq!(as_proxy_exception(&result).exception().code, "400");
}

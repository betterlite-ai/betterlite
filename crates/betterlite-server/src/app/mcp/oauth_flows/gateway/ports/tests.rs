#![cfg(test)]

use super::{
    Access, denial, required_team, route::rejection, source_identity, teams::database_fault,
};
use crate::app::mcp::state::McpState;
use crate::auth::{
    auth_model_patterns::ModelAccessRejection,
    failures::{
        StageFailure, body_too_large_response, stage_failure_response, unreadable_body_response,
    },
};
use crate::routes::tests::{empty_config, state_for};
use crate::state::auth_errors::AuthFailureHook;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::{AuthFailure, ClientFailure, as_proxy_exception};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::{
    auth_org_lookup::error::{OrgLookupError, proxy_exception},
    auth_read::table::AuthReadError,
    auth_team_lookup::{error::TeamLookupError, ports::TeamStoreError},
    jwt_team_selection::error::TeamSelectionError,
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_mcp::idp_token_exchange::DenialSource;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth as _};
use http::{HeaderMap, HeaderValue, header};
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;

#[test]
fn only_required_team_failures_retain_a_database_cause() {
    let absent = TeamLookupError::TeamNotFound {
        team_id: "red".to_owned(),
    };
    let lookup = TeamSelectionError::Lookup(Box::new(absent)).into_proxy_exception();
    let membership = TeamSelectionError::HeaderTeamMembershipDenied {
        header_value: "red".to_owned(),
    }
    .into_proxy_exception();
    let unknown = OrgLookupError::AliasNotFound {
        org_alias: "red".to_owned(),
    };
    assert!(required_team(&lookup, "red"));
    assert!(required_team(&membership, "red"));
    assert!(!required_team(&membership, "blue"));
    assert!(!required_team(&lookup, "blue"));
    assert!(!required_team(&proxy_exception(&unknown), "red"));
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
    let rejected = denial(&AuthFailure::Database(database_fault(&failure).unwrap()));
    assert_eq!(rejected.database_cause, Some(cause));
    assert!(!rejected.reason.contains("private details"));
}

#[test]
fn subject_denial_preserves_http_status_without_logging_details() {
    let rejected = denial(&AuthFailure::Http {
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
    let direct = access.request(&request, key, None).unwrap();
    assert!(!direct.headers().contains_key(header::AUTHORIZATION));
    request.uri = "/docs/token".parse().unwrap();
    let anonymous = access.request(&request, "", None).unwrap();
    assert!(!anonymous.headers().contains_key(header::AUTHORIZATION));
    let cookie = access.request(&request, key, None).unwrap();
    assert_eq!(cookie.headers()[header::AUTHORIZATION], key);
    assert!(cookie.headers()[header::AUTHORIZATION].is_sensitive());
    request
        .headers
        .insert("x-api-key", HeaderValue::from_static("alternate"));
    request.headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer original"),
    );
    let custom = access
        .request(&request, key, Some("Authorization"))
        .unwrap();
    assert_eq!(custom.headers()[header::AUTHORIZATION], "Bearer original");
    assert!(!custom.headers().contains_key("x-api-key"));
    let supplied = access.request(&request, key, None).unwrap();
    assert_eq!(supplied.headers()[header::AUTHORIZATION], "Bearer original");
}

#[tokio::test]
async fn route_auth_preserves_the_model_denial_exception() {
    let source = AuthFailure::ModelAccessDenied {
        detail: "access refused".to_owned(),
        internal_message: "private details".to_owned(),
        status_code: 403,
    };
    let ClientFailure::ModelAccessDenied(model) = as_proxy_exception(&source) else {
        panic!("expected a model denial");
    };
    let failed = StageFailure::ModelAccess(Box::new(ModelAccessRejection::Denied(Box::new(model))));
    let result = rejection(stage_failure_response(&failed)).await;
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
    let result = rejection(unreadable_body_response()).await;
    assert_eq!(as_proxy_exception(&result).exception().code, "400");
}

#[tokio::test]
async fn explicit_authorization_header_cannot_be_borrowed_from_a_cookie() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.sections.auth_headers.custom_key_header_name = Some("Authorization".to_owned());
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let request = browser("token");
    let refusal = area
        .oauth
        .route_auth
        .authenticate(&request, "Bearer sk-master", &RequestData::new())
        .await
        .unwrap_err();
    assert_eq!(as_proxy_exception(&refusal).exception().code, "401");
}

#[tokio::test]
async fn populated_authorize_query_does_not_count_as_body_bytes() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_012_f64);
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let mut request = browser("authorize?client_id=long-query-string");
    request.method = "GET".to_owned();
    request.headers.remove(header::CONTENT_TYPE);
    let populated =
        serde_json::from_str(r#"{"client_id":"long-query-string","server_id":"docs"}"#).unwrap();
    area.oauth
        .route_auth
        .authenticate(&request, "Bearer sk-master", &populated)
        .await
        .unwrap();
}

#[tokio::test]
async fn browser_policy_matches_the_decoded_server_id() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.sections.auth_request_policy.allowed_routes =
        Some(vec!["/v1/mcp/server/oauth/docs/authorize".to_owned()]);
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let mut request = browser("authorize");
    request.method = "GET".to_owned();
    request.uri = "/v1/mcp/server/oauth/%64ocs/authorize".parse().unwrap();
    let data = serde_json::from_str(r#"{"server_id":"docs"}"#).unwrap();
    area.oauth
        .route_auth
        .authenticate(&request, "Bearer sk-master", &data)
        .await
        .unwrap();
}

struct BrowserCredential;

#[async_trait]
impl CustomAuth for BrowserCredential {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        assert_eq!(request.route, "/v1/mcp/server/oauth/docs/token");
        let expected: RequestData = serde_json::from_str(
            r#"{"client_id":"browser","server_id":"docs","grant_type":"refresh_token"}"#,
        )
        .unwrap();
        assert_eq!(request.body, &expected);
        Ok(JsonData::Object(BTreeMap::from([(
            "user_id".to_owned(),
            JsonData::String("browser-user".to_owned()),
        )])))
    }
}

#[tokio::test]
async fn browser_custom_auth_receives_populated_fields_with_a_small_wire_limit() {
    let mut config = empty_config();
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_03_f64);
    config.sections.auth_request_policy.max_request_size_mb = Some(0.000_03_f64);
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom = Some(Arc::new(BrowserCredential));
    let area = McpState::shared(&state);
    let request = browser("token?client_id=browser");
    let data = serde_json::from_str(
        r#"{"server_id":"docs","client_id":"browser","grant_type":"refresh_token"}"#,
    )
    .unwrap();
    let token = area
        .oauth
        .route_auth
        .authenticate(&request, "Bearer sk-session", &data)
        .await
        .unwrap();
    assert_eq!(source_identity(&token).user_id, Some("browser-user"));
}

struct BrowserHook;

#[async_trait]
impl AuthFailureHook for BrowserHook {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let server = call.request_data.get("server_id");
        let client = call.request_data.get("client_id");
        if server != Some(&Json::Text("docs".to_owned()))
            || client != Some(&Json::Text("browser".to_owned()))
        {
            return Ok(None);
        }
        Ok(Some(AuthFailure::Http {
            detail: "client refused".to_owned(),
            param: Some("client_id".to_owned()),
            status_code: 403,
            invalid_virtual_key: false,
        }))
    }
}

#[tokio::test]
async fn browser_credential_failure_hook_receives_route_and_query_fields() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_012_f64);
    let state = state_for(&config);
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::new(BrowserHook));
    let area = McpState::shared(&state);
    let mut request = browser("authorize?client_id=browser");
    request.method = "GET".to_owned();
    request.headers.remove(header::CONTENT_TYPE);
    let data = serde_json::from_str(r#"{"server_id":"docs","client_id":"browser"}"#).unwrap();
    let failure = area
        .oauth
        .route_auth
        .authenticate(&request, "", &data)
        .await
        .unwrap_err();
    let response = as_proxy_exception(&failure);
    assert_eq!(response.exception().code, "403");
    assert_eq!(response.exception().param.as_deref(), Some("client_id"));
}

#[tokio::test]
async fn textual_wire_code_preserves_the_rendered_status() {
    let result = rejection(body_too_large_response(13, 12)).await;
    let public = as_proxy_exception(&result);
    assert_eq!(public.exception().code, "413");
    assert_eq!(
        public.exception().openai_code.as_deref(),
        Some("request_too_large")
    );
}

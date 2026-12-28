#![cfg(test)]

use super::{denial, required_team, route::rejection, source_identity, teams::database_fault};
use crate::app::mcp::oauth_flows::{request::Facts, tests::Refuse};
use crate::app::mcp::state::McpState;
use crate::auth::{
    auth_model_patterns::ModelAccessRejection,
    failures::{
        StageFailure, body_too_large_response, stage_failure_response, unreadable_body_response,
    },
    stage_request::StageRequest,
};
use crate::routes::tests::{empty_config, state_for};
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest, PostCustomAuth};
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use betterlite_auth::auth_errors::conversion::{AuthFailure, ClientFailure, as_proxy_exception};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::virtual_key_routes::caller::{AllowedRoutes, RouteCaller};
use betterlite_auth::{
    auth_org_lookup::error::{OrgLookupError, proxy_exception},
    auth_read::table::AuthReadError,
    auth_team_lookup::{error::TeamLookupError, ports::TeamStoreError},
    jwt_team_selection::error::TeamSelectionError,
};
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_mcp::idp_token_exchange::DenialSource;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth as _};
use http::{HeaderMap, HeaderValue, Request, header};
use opentelemetry::{Context, context::FutureExt as _};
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
    let matches_team = |exception, id: &str, header: &str| {
        required_team(exception, id.to_owned(), header.to_owned())
    };
    assert!(matches_team(&lookup, "red", "red"));
    assert!(matches_team(&membership, "red", "red"));
    assert!(matches_team(&membership, "blue", "red"));
    assert!(!matches_team(&membership, "red", "blue"));
    assert!(!matches_team(&lookup, "blue", "red"));
    assert!(!matches_team(&proxy_exception(&unknown), "red", "red"));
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
    let rejected = denial(
        &AuthFailure::Database(database_fault(&failure).unwrap()),
        None,
    );
    assert_eq!(rejected.database_cause, Some(cause));
    assert!(!rejected.reason.contains("private details"));
}

#[test]
fn subject_denial_preserves_http_status_without_logging_details() {
    let rejected = denial(
        &AuthFailure::Http {
            detail: "private details".to_owned(),
            param: None,
            status_code: 502,
            invalid_virtual_key: false,
        },
        None,
    );
    assert_eq!(rejected.source, DenialSource::Http { status: 502 });
    assert!(!rejected.reason.contains("private details"));
}

#[rstest]
#[case::introspection("/introspect", "Bearer sk-master", false)]
#[case::registration("/v1/mcp/server/oauth/docs/register", "Bearer sk-master", false)]
#[case::anonymous("/v1/mcp/server/oauth/docs/token", "", false)]
#[case::browser("/v1/mcp/server/oauth/docs/token", "Bearer sk-master", true)]
#[tokio::test]
async fn only_browser_requests_can_borrow_a_bearer_from_the_cookie(
    #[case] path: &str,
    #[case] selected: &str,
    #[case] admitted: bool,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let mut request = browser("token");
    request.uri = path.parse().unwrap();
    let result = area
        .oauth
        .route_auth
        .authenticate(&request, selected, &RequestData::new())
        .await;
    if admitted {
        result.unwrap();
    } else {
        let failure = result.unwrap_err();
        assert_eq!(as_proxy_exception(&failure).exception().code, "401");
    }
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
    config.sections.auth_request_policy.max_request_size_mb = Some(0.000_012_f64);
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

struct BrowserCredential {
    headers: HeaderMap,
    fields: RequestData,
    route: String,
}

impl BrowserCredential {
    fn verify(&self, request: &CustomRequest<'_>) {
        assert_eq!(request.route, self.route);
        assert_eq!(request.body, &self.fields);
        assert_eq!(request.headers, &self.headers);
    }
}

#[async_trait]
impl PostCustomAuth for BrowserCredential {
    async fn check(
        &self,
        auth: UserAPIKeyAuth,
        request: CustomRequest<'_>,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.verify(&request);
        Ok(auth)
    }
}

#[async_trait]
impl CustomAuth for BrowserCredential {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        self.verify(&request);
        Ok(JsonData::Object(BTreeMap::from([(
            "user_id".to_owned(),
            JsonData::String("browser-user".to_owned()),
        )])))
    }
}

#[rstest]
#[case::form(
    "token?client_id=browser",
    r#"{"server_id":"docs","client_id":"browser","grant_type":"refresh_token"}"#
)]
#[case::body_wins("token?client_id=query", r#"{"server_id":"docs","client_id":"body"}"#)]
#[case::registration(
    "register?client_name=query",
    r#"{"server_id":"docs","client_name":"body"}"#
)]
#[case::query(
    "authorize?client_id=browser",
    r#"{"server_id":"docs","client_id":"browser"}"#
)]
#[tokio::test]
async fn browser_custom_auth_receives_populated_fields_with_a_small_wire_limit(
    #[case] endpoint: &str,
    #[case] fields: &str,
) {
    let mut config = empty_config();
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_03_f64);
    config.sections.virtual_key_auth.post_checks = true;
    config.sections.auth_request_policy.max_request_size_mb = Some(0.000_03_f64);
    let mut request = browser(endpoint);
    if endpoint.starts_with("authorize") {
        request.method = "GET".to_owned();
        request.headers.remove(header::CONTENT_TYPE);
    } else {
        request
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static("24"));
    }
    request.headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-session"),
    );
    let data = serde_json::from_str(fields).unwrap();
    check_custom_auth(&config, &request, &data).await;
}

#[tokio::test]
async fn multipart_registration_supplies_client_name_and_server_id() {
    let mut config = empty_config();
    config.sections.virtual_key_auth.post_checks = true;
    let mut request = browser("register");
    request.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("multipart/form-data; boundary=oauth"),
    );
    let form = "--oauth\r\nContent-Disposition: form-data; name=\"client_name\"\r\n\r\nbrowser\r\n--oauth--\r\n";
    let facts = bound_request(&request, form);
    let data = serde_json::from_str(r#"{"client_name":"browser","server_id":"docs"}"#).unwrap();
    let context = Context::current_with_value(Arc::downgrade(&facts));
    check_custom_auth(&config, &request, &data)
        .with_context(context)
        .await;
}

fn bound_request(request: &RequestParts, form: &'static str) -> Arc<Facts> {
    let mut original = Request::post(request.uri.clone())
        .body(Bytes::from_static(form.as_bytes()))
        .unwrap();
    original.headers_mut().clone_from(&request.headers);
    Arc::new(Facts {
        request: original,
        base_url: String::new(),
    })
}

#[rstest]
#[case::json("/introspect", "application/json", r#"{"metadata":"{}"}"#)]
#[case::query(
    "/introspect?metadata=%7B%7D",
    "application/x-www-form-urlencoded",
    "token=opaque"
)]
#[test]
fn json_and_query_metadata_keep_their_declared_text(
    #[case] path: &str,
    #[case] media: &str,
    #[case] bytes: &'static str,
) {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, media)
        .body(Body::empty())
        .unwrap();
    let facts = StageRequest::read(&request, Some(&Bytes::from_static(bytes.as_bytes())));
    assert_eq!(
        facts.body.get("metadata"),
        Some(&Json::Text("{}".to_owned()))
    );
}

#[test]
fn registration_middleware_populates_fields_before_the_route_runs() {
    let request = Request::post("/v1/mcp/server/oauth/%64ocs/register?client_name=query")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap();
    let facts = StageRequest::read(&request, Some(&Bytes::from_static(b"client_name=browser")));
    assert_eq!(
        facts.body.get("server_id"),
        Some(&Json::Text("docs".to_owned()))
    );
    assert_eq!(
        facts.body.get("client_name"),
        Some(&Json::Text("browser".to_owned()))
    );
}

struct ConstrainedIdentity(&'static str);

#[async_trait]
impl CustomAuth for ConstrainedIdentity {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        Ok(serde_json::from_str(self.0).unwrap())
    }
}

#[rstest]
#[case::authorize("authorize", "GET")]
#[case::token("token", "POST")]
#[tokio::test]
async fn browser_returns_the_credential_before_route_admission(
    #[case] endpoint: &str,
    #[case] method: &str,
) {
    let mut state = state_for(&empty_config());
    let identity = r#"{"user_id":"browser","allowed_routes":["/v1/models"]}"#;
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom =
        Some(Arc::new(ConstrainedIdentity(identity)));
    let area = McpState::shared(&state);
    let mut request = browser(endpoint);
    request.method = method.to_owned();
    let token = area
        .oauth
        .route_auth
        .authenticate(&request, "Bearer sk-session", &RequestData::new())
        .await
        .unwrap();
    assert_eq!(source_identity(&token).user_id, Some("browser"));
    let allowed = [JsonData::String("/v1/models".to_owned())];
    assert_eq!(
        RouteCaller::of_key(&token).allowed_routes,
        AllowedRoutes::Listed(&allowed)
    );
}

#[tokio::test]
async fn registration_admission_hook_receives_form_and_path_fields() {
    let mut state = state_for(&empty_config());
    let server = Arc::get_mut(&mut state).unwrap();
    server.auth_admission.managed = None;
    server.virtual_key_auth.custom = Some(Arc::new(ConstrainedIdentity(
        r#"{"user_id":"owner","agent_id":"managed"}"#,
    )));
    *server.auth_errors.hook.lock().unwrap() = Some(Arc::new(Refuse {
        when: |call| {
            let fields = call.request_data;
            matches!(fields.get("server_id"), Some(Json::Text(server_id)) if server_id == "docs")
                && matches!(fields.get("client_name"), Some(Json::Text(client)) if client == "browser")
        },
        param: "managed-registration",
    }));
    let area = McpState::shared(&state);
    let request = browser("register");
    let facts = bound_request(&request, "client_name=browser");
    let data = serde_json::from_str(r#"{"client_name":"browser","server_id":"docs"}"#).unwrap();
    let context = Context::current_with_value(Arc::downgrade(&facts));
    let failure = area
        .oauth
        .route_auth
        .authenticate(&request, "", &data)
        .with_context(context)
        .await
        .unwrap_err();
    let public = as_proxy_exception(&failure);
    assert_eq!(public.exception().code, "403");
    assert_eq!(
        public.exception().param.as_deref(),
        Some("managed-registration")
    );
}

async fn check_custom_auth(config: &Config, request: &RequestParts, data: &RequestData) {
    let mut state = state_for(config);
    let hook = Arc::new(BrowserCredential {
        headers: request.headers.clone(),
        fields: data.clone(),
        route: request.uri.path().to_owned(),
    });
    let slot = &mut Arc::get_mut(&mut state).unwrap().virtual_key_auth;
    slot.custom = Some(Arc::<BrowserCredential>::clone(&hook));
    slot.post = Some(hook);
    let area = McpState::shared(&state);
    let auth = &area.oauth.route_auth;
    let token = auth
        .authenticate(request, "Bearer sk-session", data)
        .await
        .unwrap();
    assert_eq!(source_identity(&token).user_id, Some("browser-user"));
}

#[tokio::test]
async fn browser_credential_failure_hook_receives_route_and_query_fields() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_012_f64);
    let state = state_for(&config);
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::new(Refuse {
        when: |call| {
            let fields = call.request_data;
            matches!(fields.get("server_id"), Some(Json::Text(server)) if server == "docs")
                && matches!(fields.get("client_id"), Some(Json::Text(client)) if client == "browser")
        },
        param: "client_id",
    }));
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

#[rstest]
#[case::registration("register", "POST", "%64ocs", "docs")]
#[case::encoded("authorize", "GET", "%64ocs", "docs")]
#[case::space("authorize", "GET", "my%20docs", "my docs")]
#[case::question("authorize", "GET", "my%3Fdocs", "my?docs")]
#[tokio::test]
async fn denial_hook_sees_the_registration_id_and_decoded_browser_route(
    #[case] endpoint: &str,
    #[case] method: &str,
    #[case] encoded: &str,
    #[case] decoded: &str,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-master"));
    let state = state_for(&config);
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::new(Refuse {
        when: |call| {
            let Some(Json::Text(id)) = call.request_data.get("server_id") else {
                return false;
            };
            call.route == format!("/v1/mcp/server/oauth/{id}/register")
                || call.route == format!("/v1/mcp/server/oauth/{id}/authorize")
        },
        param: "server_id",
    }));
    let area = McpState::shared(&state);
    let mut request = browser(endpoint);
    request.method = method.to_owned();
    request.uri = format!("/v1/mcp/server/oauth/{encoded}/{endpoint}")
        .parse()
        .unwrap();
    request.headers.remove(header::CONTENT_TYPE);
    let data = RequestData::from([("server_id".to_owned(), Json::Text(decoded.to_owned()))]);
    let failure = area
        .oauth
        .route_auth
        .authenticate(&request, "", &data)
        .await
        .unwrap_err();
    let public = as_proxy_exception(&failure);
    assert_eq!(public.exception().code, "403");
    assert_eq!(public.exception().param.as_deref(), Some("server_id"));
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

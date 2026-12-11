#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Extension};
use axum::http::Extensions;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_identity::error::AgentIdentityError;
use betterlite_auth::auth_backend_dispatch::ports::{
    AuthBackend as JwtBackend, AuthError, AuthenticatedKey, ModelFacts, ModelRequest,
    ModelResolver, Ports, RequestContext,
};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use super::run;
use crate::auth::auth_identity::credential_stages::{self, CredentialInput, CredentialStage};
use crate::auth::auth_identity::{
    AuthBackend, INSTALLED_STAGES, StageFailure, StageInput, dispatch, prefetch_stage,
};
use crate::auth::auth_key_lookup::master_key_context;
use crate::error_body::AuthenticationFailure;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const OPAQUE: &str = "opaque-token";
// {"alg":"none"} . {"iss":"idp.example","sub":"user-1"} . "sig"
const IDP_JWT: &str = "eyJhbGciOiJub25lIn0.eyJpc3MiOiJpZHAuZXhhbXBsZSIsInN1YiI6InVzZXItMSJ9.c2ln";

fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the test config loads")
}

fn jwt_config() -> Config {
    config("general_settings:\n  master_key: secret-master-key\n  enable_jwt_auth: true\n")
}

fn oauth_config() -> Config {
    config("general_settings:\n  master_key: secret-master-key\n  enable_oauth2_auth: true\n")
}

// an introspection endpoint that cannot parse makes the enabled OAuth branch fail before any request leaves
fn broken_introspection_config() -> Config {
    let lookup = BTreeMap::from([(
        "OAUTH_TOKEN_INFO_ENDPOINT".to_owned(),
        "not-a-url".to_owned(),
    )]);
    ConfigLoader { lookup }
        .load("general_settings:\n  master_key: secret-master-key\n  enable_oauth2_auth: true\n")
        .expect("the introspection config loads")
}

fn parts_for(token: &str) -> Parts {
    Request::post(ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("the request builds")
        .into_parts()
        .0
}

fn application_on(state: Arc<ServerState>) -> Router {
    routes::router(
        state,
        Arc::new(AtomicBool::new(false)),
        Router::new().route(ROUTE, post(downstream)),
        Router::new(),
    )
}

fn application(config: &Config) -> Router {
    application_on(state_for(config))
}

async fn downstream(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

// MIT LiteLLM refuses enable_jwt_auth without a license; the MIT rewrite runs the configured branch
#[tokio::test]
async fn jwt_without_license() {
    let state = state_for(&jwt_config());
    let parts = parts_for(IDP_JWT);
    let credential = SecretString::from(IDP_JWT.to_owned());
    let Err(failure) = run(&state, &parts, &JsonObject::new(), Some(&credential)).await else {
        panic!("the enabled JWT branch without an installed backend refuses the request");
    };
    let StageFailure::Credential(CredentialStage::BackendDispatch, exception) = failure else {
        panic!("the backend-dispatch stage owns the failure");
    };
    assert_eq!(
        exception.message,
        "general_settings.enable_jwt_auth is set but no JWT verifier was configured"
    );
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert_eq!(exception.param, None);
}

// the same for enable_oauth2_auth: the enabled branch answers with its own introspection error, not premium_user
#[tokio::test]
async fn oauth_without_license() {
    let state = state_for(&oauth_config());
    let parts = parts_for(OPAQUE);
    let credential = SecretString::from(OPAQUE.to_owned());
    let Err(failure) = run(&state, &parts, &JsonObject::new(), Some(&credential)).await else {
        panic!("the enabled OAuth branch without an endpoint refuses the request");
    };
    let StageFailure::Credential(CredentialStage::BackendDispatch, exception) = failure else {
        panic!("the backend-dispatch stage owns the failure");
    };
    assert_eq!(
        exception.message,
        "Authentication Error, OAUTH_TOKEN_INFO_ENDPOINT environment variable is not set"
    );
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.code, "401");
}

// an OAuth2-enabled route with no credential refuses at the gateway instead of introspecting an empty token
#[tokio::test]
async fn oauth_without_credential_refuses() {
    let state = state_for(&oauth_config());
    let parts = Request::post(ROUTE)
        .body(Body::empty())
        .expect("the request builds")
        .into_parts()
        .0;
    let Err(failure) = run(&state, &parts, &JsonObject::new(), None).await else {
        panic!("an absent credential on the OAuth2 branch refuses the request");
    };
    let StageFailure::Authentication(missing) = failure else {
        panic!("the missing credential keeps its own failure");
    };
    assert!(matches!(*missing, AuthenticationFailure::Missing));
}

// the B732 constructor reaches this production stage, and the stage hands the caller on unchanged
#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::Credential(CredentialStage::BackendDispatch)));
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let Ok(Some(context)) = master_key_context(Some(&master_key), &master_key) else {
        panic!("the master key authenticates");
    };
    let request = Request::post(ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    let Ok(staged) = credential_stages::stage_input(
        CredentialStage::BackendDispatch,
        &request,
        Some(&context),
        None,
    ) else {
        panic!("the backend-dispatch stage builds its input");
    };
    assert!(
        matches!(
            &staged,
            StageInput::Credential(CredentialInput::BackendDispatch(_))
        ),
        "the B732 constructor dispatches to the production backend-dispatch step"
    );
    let Ok(prefetched) = prefetch_stage(staged).await else {
        panic!("the backend-dispatch stage has no prefetch work");
    };
    let Ok(forwarded) = dispatch(
        AuthBackend::Credential(CredentialStage::BackendDispatch),
        &prefetched,
        &master_key,
    ) else {
        panic!("the production backend-dispatch stage forwards the caller");
    };
    assert_eq!(forwarded.principal.subject, context.principal.subject);
}

// a failing OAuth introspection is the request's answer: the downstream handler never runs
#[tokio::test]
async fn failure_stops_downstream() {
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = Request::builder()
        .method("POST")
        .uri(ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {OPAQUE}"))
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&reached));
    let response = application(&broken_introspection_config())
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(
        text.contains("the OAuth token info endpoint is not a URL"),
        "{text}"
    );
    assert!(!reached.load(Ordering::Acquire));
}

// the proxy branches read the socket peer, never a forwarded header
#[test]
fn direct_peer_reads_connect_info() {
    let mut extensions = Extensions::new();
    assert_eq!(super::direct_peer(&extensions), None);
    extensions.insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4242))));
    assert_eq!(
        super::direct_peer(&extensions).as_deref(),
        Some("203.0.113.7")
    );
}

// the standard JWT operation receives the credential and the request's body, route, safe headers, query and method
struct EchoBackend;

#[async_trait]
impl JwtBackend for EchoBackend {
    async fn jwt(
        &self,
        token: SecretString,
        request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AuthError> {
        let message = format!(
            "{token}|{route}|{method}|{flow}|{model}|{authorization}",
            token = token.expose_secret(),
            route = request.route,
            method = request.method.unwrap_or_default(),
            flow = request.query.get("model").map_or("none", text_value),
            model = request.body.get("model").map_or("none", text_value),
            authorization = request
                .headers
                .get("authorization")
                .map_or("none", String::as_str),
        );
        Err(AuthError::Identity(AgentIdentityError {
            status: 401_u16,
            message,
        }))
    }
}

fn text_value(value: &Json) -> &str {
    match value {
        Json::Text(text) => text.as_str(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => "other",
    }
}

fn echo_ports() -> Ports {
    Ports {
        backend: Some(Arc::new(EchoBackend)),
        mapping: None,
        agents: None,
        verification: None,
        users: None,
        projects: None,
        models: None,
        budgets: None,
    }
}

#[tokio::test]
async fn standard_jwt_receives_request_facts() {
    let state = state_for(&jwt_config());
    state
        .auth_backend_dispatch
        .install(echo_ports())
        .expect("the standard JWT backend installs");
    let request = Request::builder()
        .method("POST")
        .uri(format!("{ROUTE}?model=query-model"))
        .header(header::AUTHORIZATION, format!("Bearer {IDP_JWT}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"model":"gpt-4o"}"#))
        .expect("the request builds");
    let response = application_on(state)
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    let expected = format!("{IDP_JWT}|{ROUTE}|POST|query-model|gpt-4o|Bearer {IDP_JWT}");
    assert!(text.contains(&expected), "{text}");
}

// an authenticated JWT takes its request principal from the key the standard builder resolved
struct PrincipalBackend;

#[async_trait]
impl JwtBackend for PrincipalBackend {
    async fn jwt(
        &self,
        _token: SecretString,
        _request: RequestContext<'_>,
    ) -> Result<AuthenticatedKey, AuthError> {
        let fields =
            serde_json::from_str(r#"{"user_id":"jwt-user"}"#).expect("the key fields decode");
        Ok(AuthenticatedKey {
            token: UserAPIKeyAuth::construct(AuthInput::Dict(fields))
                .expect("the key view constructs"),
            user_object: None,
            is_proxy_admin: false,
        })
    }
}

// A zero-cost model skips the budget and project lookups the test installs no ports for.
struct ZeroCostModels;

#[async_trait]
impl ModelResolver for ZeroCostModels {
    async fn resolve(&self, _request: ModelRequest<'_>) -> Result<ModelFacts, AuthFailure> {
        Ok(ModelFacts {
            label: "test-model".to_owned(),
            budget_names: Vec::new(),
            zero_cost: true,
        })
    }
}

fn principal_ports() -> Ports {
    Ports {
        backend: Some(Arc::new(PrincipalBackend)),
        mapping: None,
        agents: None,
        verification: None,
        users: None,
        projects: None,
        models: Some(Arc::new(ZeroCostModels)),
        budgets: None,
    }
}

#[tokio::test]
async fn jwt_projects_the_request_principal() {
    let state = state_for(&jwt_config());
    state
        .auth_backend_dispatch
        .install(principal_ports())
        .expect("the JWT backend installs");
    let parts = parts_for(IDP_JWT);
    let credential = SecretString::from(IDP_JWT.to_owned());
    let Ok(Some(context)) = run(&state, &parts, &JsonObject::new(), Some(&credential)).await else {
        panic!("the installed JWT backend authenticates the request");
    };
    assert_eq!(context.principal.subject, "jwt-user");
}

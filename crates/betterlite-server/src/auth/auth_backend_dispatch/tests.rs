#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Extensions, HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::auth_backend_dispatch::ports::BACKEND_MISSING;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::run;
use crate::auth::auth_identity::credential_stages::{self, CredentialInput, CredentialStage};
use crate::auth::auth_identity::{
    AuthBackend, INSTALLED_STAGES, StageFailure, StageInput, dispatch, prefetch_stage,
};
use crate::auth::auth_key_lookup::master_key_context;
use crate::routes;
use crate::routes::tests::state_for;

const ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const OPAQUE: &str = "opaque-token";
// {"alg":"none"} . {"iss":"https://idp.example","sub":"user-1"} . "sig"
const IDP_JWT: &str =
    "eyJhbGciOiJub25lIn0.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlIiwic3ViIjoidXNlci0xIn0.c2ln";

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

fn bearer(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("the bearer header is valid"),
    );
    headers
}

fn application(config: &Config) -> Router {
    routes::router(
        state_for(config),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(ROUTE, post(downstream)),
        Router::new(),
    )
}

async fn downstream(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

// MIT LiteLLM refuses enable_jwt_auth without a license; the MIT rewrite runs the configured branch
#[tokio::test]
async fn jwt_without_license() {
    let state = state_for(&jwt_config());
    let headers = bearer(IDP_JWT);
    let request_extensions = Extensions::new();
    let Err(failure) = run(&state, &headers, ROUTE, &request_extensions).await else {
        panic!("the enabled JWT branch without an installed backend refuses the request");
    };
    let StageFailure::Credential(CredentialStage::BackendDispatch, exception) = failure else {
        panic!("the backend-dispatch stage owns the failure");
    };
    assert_eq!(exception.message, BACKEND_MISSING);
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.code, "500");
    assert_eq!(exception.param, None);
}

// the same for enable_oauth2_auth: the enabled branch answers with its own introspection error, not premium_user
#[tokio::test]
async fn oauth_without_license() {
    let state = state_for(&oauth_config());
    let headers = bearer(OPAQUE);
    let request_extensions = Extensions::new();
    let Err(failure) = run(&state, &headers, ROUTE, &request_extensions).await else {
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

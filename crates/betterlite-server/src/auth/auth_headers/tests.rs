#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::auth_headers::public_route::requires_auth_despite_public;
use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::stage_input;
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::auth_key_lookup::ConfiguredMasterKey;
use crate::auth::failures::stage_failure_response;
use crate::error_body::AuthenticationFailure;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const MODEL_ROUTE: &str = "/v1/files";
const MASTER_KEY: &str = "secret-master-key";

fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the test config loads")
}

fn master_config() -> Config {
    config(
        "general_settings:\n  master_key: secret-master-key\n  litellm_key_header_name: X-Custom\n",
    )
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

// the identity a virtual key lookup projects; the stage agrees on the presented key, not this stored token id
fn key_context(master_key: &SecretString, token_id: &str) -> AuthContext {
    let mut context = master_context(master_key);
    context.principal.subject = "user-1".to_owned();
    context.principal.credential_ref = CredentialRef {
        key_id: None,
        token_id: Some(token_id.to_owned()),
    };
    context
}

fn request_to(
    state: &Arc<ServerState>,
    master_key: &SecretString,
    route: &str,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder().method("POST").uri(route);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).expect("the request builds");
    request.extensions_mut().insert(Arc::clone(state));
    request
        .extensions_mut()
        .insert(ConfiguredMasterKey(master_key.clone()));
    request
}

fn accepts(
    config: &Config,
    context: &AuthContext,
    master_key: &SecretString,
    route: &str,
    headers: &[(&str, &str)],
) -> bool {
    let request = request_to(&state_for(config), master_key, route, headers);
    matches!(
        stage_input(&request, Some(context)),
        Ok(StageInput::Authenticated(_))
    )
}

// the production stage behind a real HTTP route, through the request constructor the pipeline calls
async fn guard(request: Request<Body>, next: Next) -> Response {
    let context = request.extensions().get::<AuthContext>().cloned();
    match stage_input(&request, context.as_ref()) {
        Ok(StageInput::Authenticated(_)) => next.run(request).await,
        Ok(_) => stage_failure_response(&StageFailure::from(AuthenticationFailure::Missing)),
        Err(failure) => stage_failure_response(&failure),
    }
}

fn guarded_application(config: &Config, context: AuthContext, reached: &Arc<AtomicBool>) -> Router {
    Router::new()
        .route(MODEL_ROUTE, post(mark_called))
        .layer(middleware::from_fn(guard))
        .layer(Extension(state_for(config)))
        .layer(Extension(context))
        .layer(Extension(Arc::clone(reached)))
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

async fn run_request(
    application: Router,
    reached: &Arc<AtomicBool>,
    master_key: &SecretString,
    headers: &[(&str, &str)],
) -> (StatusCode, String, bool) {
    let mut builder = Request::builder().method("POST").uri(MODEL_ROUTE);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).expect("the request builds");
    request
        .extensions_mut()
        .insert(ConfiguredMasterKey(master_key.clone()));
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    (status, text, reached.load(Ordering::Acquire))
}

#[test]
fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthHeaders));
    let position = INSTALLED_STAGES
        .iter()
        .position(|backend| *backend == AuthBackend::AuthHeaders)
        .expect("the auth headers stage is installed");
    let network = INSTALLED_STAGES
        .iter()
        .position(|backend| *backend == AuthBackend::TrustedNetwork)
        .expect("the trusted network stage is installed");
    assert_eq!(
        position,
        network + 1,
        "the credential headers are checked after the network identity is stamped"
    );
    assert_eq!(
        INSTALLED_STAGES.get(position + 1),
        Some(&AuthBackend::AuthRequestPolicy)
    );

    // the metrics override travels through the B732 constructor into the typed slot
    let metrics = config("litellm_settings:\n  require_auth_for_metrics_endpoint: false\n");
    let state = state_for(&metrics);
    assert!(!state.auth_headers.settings.metrics_required);
    assert!(!requires_auth_despite_public(
        "/metrics/",
        state.auth_headers.settings.metrics_required,
    ));

    // the same constructor feeds the production stage, which accepts the presented master key through the custom header it configured
    let config = master_config();
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    assert!(accepts(
        &config,
        &master_context(&master_key),
        &master_key,
        MODEL_ROUTE,
        &[
            (header::AUTHORIZATION.as_str(), "Bearer secret-master-key"),
            ("x-custom", "Bearer secret-master-key"),
        ],
    ));
}

#[test]
fn the_selected_key_must_match_the_presented_key() {
    let configured = master_config();
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let custom = ("x-custom", "Bearer key-a");
    // the custom header selects the credential the key lookup authenticated
    assert!(accepts(
        &configured,
        &key_context(&master_key, "key-a"),
        &master_key,
        MODEL_ROUTE,
        &[(header::AUTHORIZATION.as_str(), "Bearer key-a"), custom],
    ));
    // the custom header selects another credential than the one the lookup authenticated
    assert!(!accepts(
        &configured,
        &key_context(&master_key, "key-a"),
        &master_key,
        MODEL_ROUTE,
        &[
            (header::AUTHORIZATION.as_str(), "Bearer key-a"),
            ("x-custom", "Bearer key-b")
        ],
    ));
    // the agreement reads the presented key, not the lookup's token id, which a key store may hold in another form
    let plain = config("general_settings:\n  master_key: secret-master-key\n");
    assert!(accepts(
        &plain,
        &key_context(&master_key, "stored-token-id"),
        &master_key,
        MODEL_ROUTE,
        &[(header::AUTHORIZATION.as_str(), "Bearer sk-abc")],
    ));
    // the first value of a repeated header is the one both extractors read
    assert!(accepts(
        &plain,
        &master_context(&master_key),
        &master_key,
        MODEL_ROUTE,
        &[
            (header::AUTHORIZATION.as_str(), "Bearer secret-master-key"),
            (header::AUTHORIZATION.as_str(), "Bearer other-key"),
        ],
    ));
}

// The key lookup reads headers only, so a query-only generateContent credential was never authenticated; the stage refuses it instead of recording a key the lookup did not verify.
#[test]
fn a_query_only_generate_content_credential_fails_closed() {
    let config = config("general_settings:\n  master_key: secret-master-key\n");
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    assert!(!accepts(
        &config,
        &master_context(&master_key),
        &master_key,
        "/v1beta/models/gemini-pro:generateContent?key=secret-master-key",
        &[],
    ));
}

// Starlette's QueryParams keeps the last value of a repeated name, which dict(request.query_params) returns
#[test]
fn the_query_key_keeps_the_last_repeated_value() {
    assert_eq!(
        super::query_key(Some("key=other-key&key=secret-master-key")),
        Some("secret-master-key".to_owned())
    );
    assert_eq!(
        super::query_key(Some("key=secret-master-key&key=")),
        Some(String::new())
    );
    assert_eq!(super::query_key(Some("other=value")), None);
}

// the master stage forwards the lookup's authenticated input, and the header stage accepts only that input
#[test]
fn only_the_stages_that_own_the_authenticated_input_accept_it() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let authenticated = StageInput::Authenticated(Box::new(master_context(&master_key)));
    let Ok(forwarded) = dispatch(AuthBackend::MasterKey, &authenticated, &master_key) else {
        panic!("the master key stage forwards the authenticated lookup");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    let Ok(with_headers) = dispatch(AuthBackend::AuthHeaders, &authenticated, &master_key) else {
        panic!("the auth headers stage accepts the authenticated lookup");
    };
    assert_eq!(with_headers.principal.subject, "master_key");
    let Err(_rejected) = dispatch(AuthBackend::JwtKeys, &authenticated, &master_key) else {
        panic!("an unrelated stage must not accept the authenticated input");
    };
    let presented = StageInput::MasterKey(Some(master_key.clone()));
    let Err(_foreign) = dispatch(AuthBackend::AuthHeaders, &presented, &master_key) else {
        panic!("the auth headers stage must not accept the master key input");
    };
}

#[test]
fn a_disabled_pass_through_endpoint_accepts_any_credential() {
    let config = config(
        "general_settings:\n  master_key: secret-master-key\n  pass_through_endpoints:\n    - path: /v1/files\n      auth: false\n",
    );
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    assert!(accepts(
        &config,
        &key_context(&master_key, "key-a"),
        &master_key,
        MODEL_ROUTE,
        &[(header::AUTHORIZATION.as_str(), "Bearer key-b")],
    ));
}

#[tokio::test]
async fn failure_stops_downstream() {
    let config = master_config();
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let reached = Arc::new(AtomicBool::new(false));
    let application = guarded_application(&config, master_context(&master_key), &reached);
    // the configured custom header is absent, so the selector names an empty credential
    let (status, body, called) = run_request(
        application,
        &reached,
        &master_key,
        &[(header::AUTHORIZATION.as_str(), "Bearer secret-master-key")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("\"param\":\"None\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    assert!(body.contains("Malformed API Key passed in."), "{body}");
    assert!(!called);

    let allowed_reached = Arc::new(AtomicBool::new(false));
    let allowed_application =
        guarded_application(&config, master_context(&master_key), &allowed_reached);
    let (allowed_status, _allowed_body, allowed_called) = run_request(
        allowed_application,
        &allowed_reached,
        &master_key,
        &[
            (header::AUTHORIZATION.as_str(), "Bearer secret-master-key"),
            ("x-custom", "Bearer secret-master-key"),
        ],
    )
    .await;
    assert_eq!(allowed_status, StatusCode::OK);
    assert!(allowed_called);
}

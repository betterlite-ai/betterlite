use std::collections::BTreeMap;
use std::future;
use std::io::{self, ErrorKind};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::header::{ALLOW, AUTHORIZATION};
use axum::http::{HeaderValue, Method, Request as HttpRequest, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{any, get, post};
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_server_passthrough::passthrough_common_routes::ports::KeyAuthPort as _;
use futures_util::FutureExt as _;
use futures_util::stream::{once, pending};
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::net::TcpListener as AsyncListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt as _;

use super::super::{
    MASTER_KEY, MISSING_OPENAI_KEY, built, error_message, master_state, send, served,
};
use super::{BAD_BASE, BAD_BASE_MESSAGE};
use crate::app::pass_through;
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::openai_common::factory::keyed_copy;
use crate::app::pass_through::routes::openai_common::guards::{
    bounded_intake, end_intake, public_identity,
};
use crate::app::pass_through::routes::openai_common::mount;
use crate::app::pass_through::sockets::tests::support::RawClient;
use crate::passthrough::route_registration::{
    PassThroughEndpoint, initialize_pass_through_endpoints,
};
use crate::routes::guarded;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::router;
use crate::state::ServerState;

const PUBLIC_MODELS: &str = "  public_routes:\n    - /openai_passthrough/v1/models\n";
const PUBLIC_FILES: &str = "  public_routes:\n    - /openai/v1/files\n";
const ALLOWED_IPS: &str = "  allowed_ips: [10.0.0.1]\n  use_x_forwarded_for: true\n";
const CUSTOM_HEADER: &str = "  litellm_key_header_name: x-litellm-api-key\n";
const AUTHORIZATION_HEADER: &str = "  litellm_key_header_name: Authorization\n";
const FIVE: &str = "GET, POST, PUT, DELETE, PATCH";
const STALLED_ENDPOINT: &str = r#"{"path": "/openai-common-stalled", "target": "http://127.0.0.1:9/stalled", "methods": ["POST"]}"#;
const UPGRADE: [(&str, &str); 2] = [("connection", "upgrade"), ("upgrade", "websocket")];

#[derive(Deserialize)]
struct Raised {
    error: RaisedText,
}

#[derive(Deserialize)]
struct RaisedText {
    #[serde(rename = "type")]
    kind: String,
    param: Option<String>,
    code: String,
}

#[derive(Deserialize)]
struct Role {
    user_role: Option<UserRole>,
}

// bearer sends the master key in the Authorization header the key auth reads
fn sent(method: Method, path: &str, headers: &[(&str, &str)], bearer: bool) -> HttpRequest<Body> {
    let mut request = built(method, path, headers);
    if bearer {
        let value = HeaderValue::try_from(format!("Bearer {MASTER_KEY}")).unwrap();
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    request
}

// every upstream points at a listener nobody accepts on, so a handler that ran would leave a connection behind
#[rstest]
#[case::openai("/openai/v1/models", true, FIVE)]
#[case::alias("/openai_passthrough/v1/models", true, FIVE)]
#[case::native_complement("/openai/v1/responses", true, FIVE)]
#[case::cohere("/cohere/v1/chat", true, FIVE)]
#[case::nvidia("/nvidia_nim/nim-ocr/v1/infer", true, FIVE)]
#[case::deepgram("/deepgram/listen", true, "GET")]
#[case::deepgram_without_key("/deepgram/v1/listen", false, "GET")]
#[case::relay_without_key("/cohere/v1/chat", false, FIVE)]
#[case::files("/cohere/v1/files", true, FIVE)]
#[case::files_without_key("/cohere/v1/files", false, FIVE)]
#[case::openai_files("/openai/v1/files", false, FIVE)]
#[case::azure_files("/azure/v1/files", false, "POST")]
#[case::vertex_batch("/vertex_ai/v1/batches/b-1", false, "GET")]
#[case::gemini_files("/gemini/v1/files", true, FIVE)]
#[case::gemini("/gemini/v1beta/models?key=sk-openai-common-master", false, FIVE)]
#[tokio::test]
async fn head_is_refused_before_any_handler_runs(
    #[case] path: &str,
    #[case] keyed_auth: bool,
    #[case] allow: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = master_state(
        "",
        &[
            ("OPENAI_API_BASE", base.as_str()),
            ("OPENAI_API_KEY", "sk-openai-upstream"),
            ("COHERE_API_BASE", base.as_str()),
            ("COHERE_API_KEY", "cohere-upstream"),
            ("GEMINI_API_BASE", base.as_str()),
            ("GEMINI_API_KEY", "gemini-upstream"),
        ],
    );
    let request = sent(Method::HEAD, path, &[], keyed_auth);
    let app = router(state, Router::new(), Router::new());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(ALLOW).unwrap(), allow);
    // axum strips the body of an answer to HEAD
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty());
    let accepted = listener.accept().unwrap_err();
    assert_eq!(accepted.kind(), ErrorKind::WouldBlock);
}

// axum answers HEAD through the GET handler this task mounts on a template the application shares, so route_match refuses it before key auth waits on a body that never ends
#[rstest]
#[case::responses("/openai/v1/responses")]
#[case::deployment("/openai/deployments/gpt/chat/completions")]
#[tokio::test(start_paused = true)]
async fn head_on_a_shared_template_never_waits_for_its_body(#[case] path: &str) {
    let app = router(master_state("", &[]), Router::new(), Router::new());
    let unending = pending::<Result<Bytes, io::Error>>();
    let mut request = HttpRequest::builder()
        .method(Method::HEAD)
        .uri(path)
        .body(Body::from_stream(unending))
        .unwrap();
    let value = HeaderValue::try_from(format!("Bearer {MASTER_KEY}")).unwrap();
    request.headers_mut().insert(AUTHORIZATION, value);
    let answered = timeout(Duration::from_secs(1), app.oneshot(request)).await;
    let response = answered.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(ALLOW).unwrap(), FIVE);
}

// the socket port refuses the oneshot upgrade, which carries no connection to take over, with its own 400
#[tokio::test]
async fn an_upgrade_on_the_native_responses_path_reaches_the_socket_port() {
    let headers = [
        ("connection", "upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ];
    let request = sent(Method::GET, "/openai/v1/responses", &headers, true);
    let app = router(master_state("", &[]), Router::new(), Router::new());
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let text = String::from_utf8(reply.body).unwrap();
    assert!(text.contains("upgrade"), "{text}");
}

#[rstest]
#[case::native_post(Method::POST, "/openai/v1/responses")]
#[case::native_read(Method::GET, "/openai/v1/responses/resp-1")]
#[case::native_cancel(Method::POST, "/openai/v1/responses/resp-1/cancel")]
#[case::batch_create(Method::POST, "/openai/v1/batches")]
#[case::batch_read(Method::GET, "/openai/v1/batches/batch-1")]
#[case::file_delete(Method::DELETE, "/openai/v1/files/file-1")]
#[tokio::test]
async fn native_methods_keep_their_native_handlers(#[case] method: Method, #[case] path: &str) {
    let app = router(master_state("", &[]), Router::new(), Router::new());
    let reply = send(app, sent(method, path, &[], true)).await;
    assert_ne!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    let text = String::from_utf8(reply.body).unwrap();
    assert!(!text.contains(MISSING_OPENAI_KEY), "{text}");
}

#[rstest]
#[case::public("/openai_passthrough/v1/models", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::not_public("/openai_passthrough/v1/files", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn a_configured_public_route_reaches_the_pass_through_as_a_viewer(
    #[case] path: &str,
    #[case] status: StatusCode,
) {
    let app = router(
        master_state(PUBLIC_MODELS, &[]),
        Router::new(),
        Router::new(),
    );
    let reply = send(app, sent(Method::GET, path, &[], false)).await;
    assert_eq!(reply.status, status);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        assert_eq!(error_message(&reply), MISSING_OPENAI_KEY);
    }
}

// pre_db_read_auth_checks runs before the public route check, so allowed_ips still refuses a caller outside the list
#[rstest]
#[case::outside("203.0.113.9", StatusCode::FORBIDDEN)]
#[case::inside("10.0.0.1", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn a_public_route_keeps_the_request_checks(#[case] caller: &str, #[case] status: StatusCode) {
    let settings = format!("{PUBLIC_MODELS}{ALLOWED_IPS}");
    let app = router(master_state(&settings, &[]), Router::new(), Router::new());
    let headers = [("x-forwarded-for", caller)];
    let request = sent(
        Method::GET,
        "/openai_passthrough/v1/models",
        &headers,
        false,
    );
    let reply = send(app, request).await;
    assert_eq!(reply.status, status);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        assert_eq!(error_message(&reply), MISSING_OPENAI_KEY);
    }
}

// the key auth stage and the public identity both read the whole body, so the deadline starts ahead of them on every mounted route
#[rstest]
#[case::public_relay(PUBLIC_MODELS, "/openai_passthrough/v1/models", false)]
#[case::public_native(PUBLIC_FILES, "/openai/v1/files", false)]
#[case::keyed_relay("", "/cohere/v1/chat", true)]
#[case::keyed_alias("", "/openai_passthrough/v1/responses", true)]
#[case::keyed_openai("", "/openai/v1/models", true)]
#[case::keyed_complement("", "/openai/v1/files/file-1", true)]
#[case::keyed_native_batch("", "/openai/v1/batches/batch-1", true)]
#[case::keyed_native_upload("", "/cohere/v1/files", true)]
#[case::keyed_gemini_upload("", "/gemini/v1/files", true)]
#[case::keyed_encoded_prefix("", "/%6Fpenai/v1/files", true)]
#[case::keyed_encoded_alias("", "/%6Fpenai_passthrough/v1/files", true)]
#[case::keyed_escaped_segment("", "/openai/v1/%62atches", true)]
#[case::keyed_escaped_gemini("", "/gemini/v1/%66iles", true)]
#[case::keyed_shared_template("", "/openai/v1/responses/resp-1", true)]
#[case::keyed_escaped_provider("", "/openai%2Fcustom/v1/files", true)]
#[case::keyed_escaped_native("", "/openai/v1/%72esponses", true)]
#[tokio::test(start_paused = true)]
async fn a_body_that_never_ends_times_out(
    #[case] settings: &str,
    #[case] path: &str,
    #[case] bearer: bool,
) {
    let app = served(settings, &[]);
    let unending = pending::<Result<Bytes, io::Error>>();
    let mut request = HttpRequest::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from_stream(unending))
        .unwrap();
    if bearer {
        let value = HeaderValue::try_from(format!("Bearer {MASTER_KEY}")).unwrap();
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_message(&reply), "request timed out");
}

async fn outlives_the_intake() -> &'static str {
    sleep(Duration::from_secs(120)).await;
    "served"
}

// the deadline bounds only the intake, so a route that answers after it, once the key auth stage has handed the request on, still answers; on a template of the intake list route_match leaves the mount's own deadline running instead of starting one the route never ends
#[rstest]
#[case::ended("/cohere/{*endpoint}", "/cohere/v1/chat", true, StatusCode::OK)]
#[case::still_reading(
    "/cohere/{*endpoint}",
    "/cohere/v1/chat",
    false,
    StatusCode::REQUEST_TIMEOUT
)]
#[case::listed("/openai/v1/files", "/openai/v1/files", true, StatusCode::OK)]
#[tokio::test(start_paused = true)]
async fn the_key_auth_stage_ends_the_intake(
    #[case] template: &str,
    #[case] path: &str,
    #[case] ended: bool,
    #[case] status: StatusCode,
) {
    let state = master_state("", &[]);
    let mut routes = Router::new().route(template, post(outlives_the_intake));
    if ended {
        routes = routes.route_layer(from_fn(end_intake));
    }
    let app = with_key_auth(routes, &state).route_layer(from_fn(bounded_intake));
    let reply = send(app, sent(Method::POST, path, &[], true)).await;
    assert_eq!(reply.status, status);
    if status == StatusCode::OK {
        assert_eq!(String::from_utf8(reply.body).unwrap(), "served");
    }
}

fn native_application(
    state: &Arc<ServerState>,
    ps: &PassThroughState,
    application: Router,
) -> Router {
    guarded(
        with_key_auth(mount(application, ps), state),
        &state.config,
        &state.shared,
    )
}

// Once the native handler starts, the upload and key lookup deadline must no longer cut its response short.
#[rstest]
#[case::fronted("/cohere/v1/files")]
#[case::gemini("/gemini/v1/batches")]
#[case::escaped_provider("/openai%2Fcustom/v1/files")]
#[case::escaped_native("/openai/v1/%72esponses")]
#[tokio::test(start_paused = true)]
async fn a_native_route_answers_after_the_intake_ends(#[case] path: &str) {
    let state = master_state("", &[]);
    let application = Router::new()
        .route("/{provider}/v1/files", post(outlives_the_intake))
        .route("/{provider}/v1/batches", post(outlives_the_intake))
        .route("/openai/v1/responses", post(outlives_the_intake));
    let ps = PassThroughState::new(&state).unwrap();
    let app = native_application(&state, &ps, application);
    let reply = send(app, sent(Method::POST, path, &[], true)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(String::from_utf8(reply.body).unwrap(), "served");
}

// The native route layer can only release the deadline after authentication has finished.
#[rstest]
#[case::escaped_provider("/{provider}/v1/files", "/openai%2Fcustom/v1/files")]
#[case::escaped_native("/openai/v1/responses", "/openai/v1/%72esponses")]
#[case::native("/openai/v1/responses", "/openai/v1/responses")]
#[tokio::test(start_paused = true)]
async fn an_application_handler_gets_its_body_within_the_intake(
    #[case] template: &str,
    #[case] path: &str,
) {
    let state = master_state("", &[]);
    let application = Router::new().route(template, post(outlives_the_intake));
    let ps = PassThroughState::new(&state).unwrap();
    let app = native_application(&state, &ps, application);
    let unending = pending::<Result<Bytes, io::Error>>();
    let mut request = HttpRequest::builder()
        .method(Method::POST)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from_stream(unending))
        .unwrap();
    let value = HeaderValue::try_from(format!("Bearer {MASTER_KEY}")).unwrap();
    request.headers_mut().insert(AUTHORIZATION, value);
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_message(&reply), "request timed out");
}

struct StalledKey(Arc<Notify>);

#[async_trait]
impl KeyAuthenticator for StalledKey {
    async fn authenticate(&self, _presented: &str) -> Result<KeyLookupOutcome, KeyLookupError> {
        self.0.notify_one();
        future::pending().await
    }
}

#[tokio::test]
async fn a_public_native_handler_never_receives_an_unreadable_body() {
    let path = "/openai/v1/responses";
    let state = master_state("  public_routes: [/openai/v1/responses]\n", &[]);
    let ps = PassThroughState::new(&state).unwrap();
    let application = Router::new().route(path, post(answered_over_http));
    let app = native_application(&state, &ps, application);
    let failed = once(async { Err::<Bytes, io::Error>(io::Error::other("upload failed")) });
    let request = HttpRequest::post(path)
        .body(Body::from_stream(failed))
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[rstest]
#[case::escaped_responses("/openai/v1/%72esponses", 0)]
#[case::slow_upload("/openai/v1/responses", 30)]
#[case::escaped_provider("/openai%2Fcustom/v1/files", 30)]
#[tokio::test(start_paused = true)]
async fn native_intake_includes_the_key_lookup(#[case] path: &str, #[case] upload_seconds: u64) {
    let state = master_state("", &[]);
    let ps = PassThroughState::new(&state).unwrap();
    let application = Router::new()
        .route("/openai/v1/responses", post(answered_over_http))
        .route("/{provider}/v1/files", post(answered_over_http));
    let app = native_application(&state, &ps, application);
    let lookup = Arc::new(Notify::new());
    let verifier: Arc<dyn KeyAuthenticator> = Arc::new(StalledKey(Arc::clone(&lookup)));
    let upload = once(async move {
        sleep(Duration::from_secs(upload_seconds)).await;
        Ok::<_, io::Error>(Bytes::from_static(b"{}"))
    });
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(path)
        .header(AUTHORIZATION, "Bearer sk-virtual-key")
        .header("content-type", "application/json")
        .extension(verifier)
        .body(Body::from_stream(upload))
        .unwrap();
    let start = Instant::now();
    let reply = timeout(Duration::from_secs(91), send(app, request))
        .await
        .unwrap();
    assert!(lookup.notified().now_or_never().is_some());
    assert!(start.elapsed() >= Duration::from_secs(90));
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_message(&reply), "request timed out");
}

async fn echo_role(request: Request) -> String {
    match request.extensions().get::<UserAPIKeyAuth>() {
        Some(key) => {
            let role: Role = serde_json::from_str(&serde_json::to_string(key).unwrap()).unwrap();
            format!("{:?}", role.user_role)
        }
        None => "anonymous".to_owned(),
    }
}

#[rstest]
#[case::public_get(Method::GET, "/openai_passthrough/v1/models", &[], false, "Some(InternalUserViewer)")]
#[case::public_post_with_upgrade_headers(Method::POST, "/openai_passthrough/v1/models", &UPGRADE, false, "Some(InternalUserViewer)")]
#[case::public_upgrade(Method::GET, "/openai_passthrough/v1/models", &UPGRADE, false, "anonymous")]
#[case::not_public(Method::GET, "/openai_passthrough/v1/files", &[], false, "anonymous")]
#[case::already_keyed(Method::GET, "/openai_passthrough/v1/models", &[], true, "None")]
#[tokio::test]
async fn the_public_identity_is_a_viewer_only_for_a_plain_public_request(
    #[case] method: Method,
    #[case] path: &str,
    #[case] headers: &[(&str, &str)],
    #[case] with_key: bool,
    #[case] expected: &str,
) {
    let app = Router::new()
        .route("/{*path}", any(echo_role))
        .route_layer(from_fn_with_state(
            master_state(PUBLIC_MODELS, &[]),
            public_identity,
        ));
    let mut request = sent(method, path, headers, false);
    if with_key {
        let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
        request.extensions_mut().insert(key);
    }
    let reply = send(app, request).await;
    assert_eq!(String::from_utf8(reply.body).unwrap(), expected);
}

#[tokio::test]
async fn gemini_answers_the_key_auth_denial_for_a_malformed_body() {
    let state = master_state("", &[("GEMINI_API_BASE", BAD_BASE)]);
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(format!("/gemini/v1beta/models?key={MASTER_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let reply = send(router(state, Router::new(), Router::new()), request).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let raised: Raised = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(raised.error.kind, "invalid_request_error");
    assert_eq!(raised.error.param.as_deref(), Some("request_body"));
    assert_eq!(raised.error.code, "400");
}

#[rstest]
#[case::direct(Method::POST, "v1beta/models")]
#[case::files(Method::PUT, "v1/files")]
#[case::batches(Method::PATCH, "v1/batches")]
#[tokio::test(start_paused = true)]
async fn gemini_times_out_a_body_that_never_ends(#[case] method: Method, #[case] path: &str) {
    let state = master_state("", &[]);
    let unending = pending::<Result<Bytes, io::Error>>();
    let request = HttpRequest::builder()
        .method(method)
        .uri(format!("/gemini/{path}?key={MASTER_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from_stream(unending))
        .unwrap();
    let reply = send(router(state, Router::new(), Router::new()), request).await;
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_message(&reply), "request timed out");
}

// the Gemini route passes the key in the Bearer form; the intake ends once the key check returns, whatever it answers, and the route gets the body back
#[rstest]
#[case::known(MASTER_KEY, true)]
#[case::unknown("sk-wrong", false)]
#[tokio::test]
async fn the_gemini_key_check_ends_the_intake(#[case] api_key: &str, #[case] known: bool) {
    let adapter = KeyAuthAdapter {
        state: master_state("", &[]),
    };
    let done = Arc::new(Notify::new());
    let mut request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/gemini/v1beta/models")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    request
        .extensions_mut()
        .insert(IntakeDone(Arc::clone(&done)));
    let checked = adapter
        .authenticate(
            &SecretString::from(format!("Bearer {api_key}")),
            &mut request,
        )
        .await;
    assert_eq!(checked.is_ok(), known);
    assert!(done.notified().now_or_never().is_some());
    let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        &body[..],
        if known {
            b"{}".as_slice()
        } else {
            b"".as_slice()
        }
    );
}

#[tokio::test]
async fn the_gemini_key_check_refuses_a_key_that_is_no_header_value() {
    let adapter = KeyAuthAdapter {
        state: master_state("", &[]),
    };
    let mut request = Request::new(Body::empty());
    let checked = adapter
        .authenticate(&SecretString::from("sk-\nsplit".to_owned()), &mut request)
        .await;
    assert_eq!(checked.unwrap_err().status(), StatusCode::UNAUTHORIZED);
}

// user_api_key_auth reads litellm_key_header_name from the request before the explicit key, so a Gemini caller may send the proxy key there and needs no query key
#[rstest]
#[case::litellm_header(CUSTOM_HEADER, "x-litellm-api-key")]
#[case::authorization(AUTHORIZATION_HEADER, "authorization")]
#[tokio::test]
async fn gemini_authenticates_the_configured_key_header(
    #[case] settings: &str,
    #[case] name: &str,
) {
    let state = master_state(settings, &[("GEMINI_API_BASE", BAD_BASE)]);
    let value = format!("Bearer {MASTER_KEY}");
    let headers = [(name, value.as_str())];
    let request = built(Method::GET, "/gemini/v1beta/models", &headers);
    let reply = send(router(state, Router::new(), Router::new()), request).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), BAD_BASE_MESSAGE);
}

#[rstest]
#[case::configured(CUSTOM_HEADER, true)]
#[case::unset("", false)]
fn the_key_check_copy_keeps_only_the_configured_key_header(
    #[case] settings: &str,
    #[case] kept: bool,
) {
    let state = master_state(settings, &[]);
    let original = built(
        Method::GET,
        "/gemini/v1beta/models",
        &[
            ("x-litellm-api-key", "Bearer sk-custom"),
            ("x-api-key", "sk-anthropic"),
        ],
    );
    let credential = HeaderValue::from_static("Bearer sk-gemini-secret");
    let keyed = keyed_copy(&state, original, credential);
    let headers = keyed.headers();
    assert_eq!(headers.contains_key("x-litellm-api-key"), kept);
    assert!(!headers.contains_key("x-api-key"));
    assert_eq!(headers[AUTHORIZATION], "Bearer sk-gemini-secret");
    assert!(headers[AUTHORIZATION].is_sensitive());
    let printed = format!("{headers:?}");
    assert!(!printed.contains("sk-gemini-secret"), "{printed}");
    assert!(!printed.contains("sk-custom"), "{printed}");
}

// with Authorization as the configured key header the caller's own Authorization is the key user_api_key_auth reads, so the copy keeps it as sent or absent
#[rstest]
#[case::sent(&[("authorization", "Bearer sk-caller")], Some("Bearer sk-caller"))]
#[case::absent(&[], None)]
fn a_configured_authorization_header_stays_as_sent(
    #[case] sent: &[(&str, &str)],
    #[case] kept: Option<&str>,
) {
    let state = master_state(AUTHORIZATION_HEADER, &[]);
    let original = built(Method::GET, "/gemini/v1beta/models", sent);
    let credential = HeaderValue::from_static("Bearer sk-gemini-secret");
    let keyed = keyed_copy(&state, original, credential);
    let found = keyed.headers().get(AUTHORIZATION);
    assert_eq!(found.map(|value| value.to_str().unwrap()), kept);
    assert!(found.is_none_or(HeaderValue::is_sensitive));
}

// every socket of the mounted family takes its session from the one socket port of the PassThroughState mount reads, so with its one session taken neither the alias nor a files path upgrades, however its prefix is spelled, and once it is free an escaped files upgrade reaches the WebSocket route
#[tokio::test]
async fn the_files_upgrade_and_the_alias_share_one_socket_capacity() {
    let state = master_state("  max_in_flight_requests_per_worker: 1\n", &[]);
    let ps = PassThroughState::new(&state).unwrap();
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let mounted = listener.local_addr().unwrap();
    let app = guarded(
        with_key_auth(mount(Router::new(), &ps), &state),
        &state.config,
        &state.shared,
    );
    let mut serving = JoinSet::new();
    serving.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let bearer = format!("Bearer {MASTER_KEY}");
    let key = [("authorization", bearer.as_str())];
    let session = Arc::clone(&ps.sockets.capacity)
        .try_acquire_owned()
        .unwrap();
    let (_files, refused) = RawClient::upgrade(mounted, "/openai/v1/files", &key).await;
    assert_eq!(refused.status, 503);
    let alias_path = "/openai_passthrough/v1/realtime";
    let (_alias, alias) = RawClient::upgrade(mounted, alias_path, &key).await;
    assert_eq!(alias.status, 503);
    let escaped_path = "/%6Fpenai/v1/%66iles";
    let (_escaped, escaped) = RawClient::upgrade(mounted, escaped_path, &key).await;
    assert_eq!(escaped.status, 503);
    drop(session);
    let (_next, accepted) = RawClient::upgrade(mounted, escaped_path, &key).await;
    assert_eq!(accepted.status, 101);
}

async fn answered_over_http() -> &'static str {
    "over http"
}

const RESPONSE_ITEM: &str = "/openai/v1/%72esponses/resp-1";
const INPUT_ITEMS: &str = "/openai/v1/responses/resp-1/input_items";
const ESCAPED_FILES: &str = "/openai%2Fcustom/v1/files";

fn native_reads() -> Router {
    let answered = get(answered_over_http).delete(answered_over_http);
    Router::new()
        .route("/openai/v1/responses/{response_id}", answered)
        .route(
            "/openai/v1/responses/{response_id}/input_items",
            get(answered_over_http),
        )
        .route("/openai/v1/realtime", get(answered_over_http))
        .route("/{provider}/v1/files", get(answered_over_http))
        .route("/{provider}/v1/batches", get(answered_over_http))
}

// The dedicated realtime socket and ordinary HTTP calls keep their native handlers.
#[rstest]
#[case::plain_read(Method::GET, RESPONSE_ITEM, &[])]
#[case::input_items(Method::GET, INPUT_ITEMS, &[])]
#[case::encoded_provider_read(Method::GET, ESCAPED_FILES, &[])]
#[case::delete_with_upgrade(Method::DELETE, RESPONSE_ITEM, &UPGRADE)]
#[case::realtime_upgrade(Method::GET, "/openai/v1/realtime", &UPGRADE)]
#[tokio::test]
async fn ordinary_requests_stay_with_the_application(
    #[case] method: Method,
    #[case] path: &str,
    #[case] headers: &[(&str, &str)],
) {
    let state = master_state("", &[]);
    let ps = PassThroughState::new(&state).unwrap();
    let app = native_application(&state, &ps, native_reads());
    let reply = send(app, sent(method, path, headers, true)).await;
    assert_eq!(String::from_utf8(reply.body).unwrap(), "over http");
}

#[tokio::test]
async fn deleting_input_items_uses_the_openai_relay() {
    let state = master_state("", &[]);
    let ps = PassThroughState::new(&state).unwrap();
    let app = native_application(&state, &ps, native_reads());
    let reply = send(app, sent(Method::DELETE, INPUT_ITEMS, &[], true)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), MISSING_OPENAI_KEY);
}

// WebSocket auth uses the decoded path even when axum selects the generic provider template.
#[rstest]
#[case::response_item(RESPONSE_ITEM)]
#[case::inputs(INPUT_ITEMS)]
#[case::encoded_provider(ESCAPED_FILES)]
#[case::encoded_alias("/openai_passthrough%2fcustom/v1/batches")]
#[tokio::test]
async fn native_upgrades_take_a_socket_session(#[case] path: &str) {
    let state = master_state("  max_in_flight_requests_per_worker: 1\n", &[]);
    let ps = PassThroughState::new(&state).unwrap();
    let app = native_application(&state, &ps, native_reads());
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let mounted = listener.local_addr().unwrap();
    let mut serving = JoinSet::new();
    serving.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let bearer = format!("Bearer {MASTER_KEY}");
    let key = [("authorization", bearer.as_str())];
    let session = Arc::clone(&ps.sockets.capacity)
        .try_acquire_owned()
        .unwrap();
    let (_anonymous, denial) = RawClient::upgrade(mounted, path, &[]).await;
    assert_eq!(denial.status, 403);
    let (_item, refused) = RawClient::upgrade(mounted, path, &key).await;
    assert_eq!(refused.status, 503);
    drop(session);
    let (_next, accepted) = RawClient::upgrade(mounted, path, &key).await;
    assert_eq!(accepted.status, 101);
}

// a configured endpoint has no route of this family to end an intake deadline, so the pass-through mount reads its whole body within the 90 seconds itself
#[tokio::test(start_paused = true)]
async fn a_configured_endpoint_reads_its_body_within_the_intake() {
    let state = master_state("", &[]);
    let endpoint: PassThroughEndpoint = serde_json::from_str(STALLED_ENDPOINT).unwrap();
    let shared = &state.shared;
    initialize_pass_through_endpoints(
        &shared.config_sync.pass_through.routes,
        &[endpoint],
        None,
        &shared.secrets,
        &shared.environment,
    )
    .await
    .unwrap();
    let app = pass_through::mount(Router::new(), &state);
    let unending = pending::<Result<Bytes, io::Error>>();
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/openai-common-stalled")
        .body(Body::from_stream(unending))
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_message(&reply), "request timed out");
}

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::net::TcpListener;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::header::ALLOW;
use axum::http::{Method, Request as HttpRequest, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::any;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_server_passthrough::passthrough_common_routes::ports::KeyAuthPort as _;
use futures_util::FutureExt as _;
use futures_util::stream::pending;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::sync::Notify;
use tower::ServiceExt as _;

use super::super::guards::public_identity;
use super::{MASTER_KEY, MISSING_OPENAI_KEY, error_message, master_state, send};
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::routes::tests::router;

const PUBLIC_MODELS: &str = "  public_routes:\n    - /openai_passthrough/v1/models\n";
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

fn keyed(method: Method, path: &str, headers: &[(&str, &str)]) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {MASTER_KEY}"));
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

// every upstream points at a listener nobody accepts on, so a handler that ran would leave a connection behind
#[rstest]
#[case::openai("/openai/v1/models", true)]
#[case::alias("/openai_passthrough/v1/models", true)]
#[case::native_complement("/openai/v1/responses", true)]
#[case::cohere("/cohere/v1/chat", true)]
#[case::nvidia("/nvidia_nim/nim-ocr/v1/infer", true)]
#[case::deepgram("/deepgram/listen", true)]
#[case::gemini("/gemini/v1beta/models?key=sk-openai-common-master", false)]
#[tokio::test]
async fn head_is_refused_before_any_handler_runs(#[case] path: &str, #[case] keyed_auth: bool) {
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
    let request = if keyed_auth {
        keyed(Method::HEAD, path, &[])
    } else {
        HttpRequest::builder()
            .method(Method::HEAD)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    };
    let app = router(state, Router::new(), Router::new());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(ALLOW).unwrap(),
        "GET, POST, PUT, DELETE, PATCH"
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], br#"{"detail":"Method Not Allowed"}"#);
    let accepted = listener.accept().unwrap_err();
    assert_eq!(accepted.kind(), ErrorKind::WouldBlock);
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
    let request = keyed(Method::GET, "/openai/v1/responses", &headers);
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
#[tokio::test]
async fn native_methods_keep_their_native_handlers(#[case] method: Method, #[case] path: &str) {
    let app = router(master_state("", &[]), Router::new(), Router::new());
    let reply = send(app, keyed(method, path, &[])).await;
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
    let request = HttpRequest::builder()
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let reply = send(app, request).await;
    assert_eq!(reply.status, status);
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        assert_eq!(error_message(&reply), MISSING_OPENAI_KEY);
    }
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
    let public = Arc::new(vec!["/openai_passthrough/v1/models".to_owned()]);
    let app = Router::new()
        .route("/{*path}", any(echo_role))
        .route_layer(from_fn_with_state(public, public_identity));
    let mut builder = HttpRequest::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    if with_key {
        let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
        request.extensions_mut().insert(key);
    }
    let reply = send(app, request).await;
    assert_eq!(String::from_utf8(reply.body).unwrap(), expected);
}

#[tokio::test]
async fn gemini_answers_the_key_auth_denial_for_a_malformed_body() {
    let state = master_state("", &[("GEMINI_API_BASE", "not a url")]);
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

#[tokio::test(start_paused = true)]
async fn gemini_times_out_a_body_that_never_ends() {
    let state = master_state("", &[]);
    let unending = pending::<Result<Bytes, io::Error>>();
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri(format!("/gemini/v1beta/models?key={MASTER_KEY}"))
        .header("content-type", "application/json")
        .body(Body::from_stream(unending))
        .unwrap();
    let reply = send(router(state, Router::new(), Router::new()), request).await;
    assert_eq!(reply.status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_message(&reply), "request timed out");
}

// the intake ends once the key check returns, whatever it answers, and the route gets the body back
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
        .authenticate(&SecretString::from(api_key.to_owned()), &mut request)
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

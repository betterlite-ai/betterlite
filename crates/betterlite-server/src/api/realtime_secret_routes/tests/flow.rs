use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_model_patterns::denial::model_denied_client_message;
use betterlite_config::types::Config;
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_TRANSCRIPTION_MODEL, RealtimeSessionType,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::api::request_intake::IntakeCaller;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::pass_through::configured::answers::exception_response;
use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

use super::super::errors::{Raised, Route, internal_answer};
use super::super::flow as route_flow;
use super::super::hooks::{
    FailureCall, HookError, JsonObject, PassThroughHooks, PreCallCall, RealtimeSecretHooks,
};
use super::super::response;
use super::super::state::RouteState;
use super::super::{CLIENT_SECRETS_PATH, TRANSCRIPTION_SESSIONS_PATH, mount_with_hooks};
use super::{at, caller, config, models, open_token, read, read_json, text};

fn request(body: &str) -> Request<Body> {
    Request::post(CLIENT_SECRETS_PATH)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn served_models(port: u16) -> Config {
    config(&format!(
        "model_list:
  - model_name: gpt-realtime
    litellm_params:
      model: openai/gpt-realtime
      api_key: upstream-key
      api_base: http://127.0.0.1:{port}
  - model_name: speech-realtime
    litellm_params:
      model: openai/gpt-4o-transcribe
      extra_headers: {{X-Tenant: speech}}
      api_key: upstream-key
      api_base: http://127.0.0.1:{port}
  - model_name: {DEFAULT_TRANSCRIPTION_MODEL}
    litellm_params:
      model: openai/gpt-4o-transcribe
      extra_headers: {{X-Tenant: default-speech}}
      api_key: upstream-key
      api_base: http://127.0.0.1:{port}
"
    ))
}

fn intake_call(
    server: &Arc<ServerState>,
    auth: &AuthContext,
    request: &Request<Body>,
) -> IntakeCaller {
    IntakeCaller {
        server: Some(Arc::clone(server)),
        auth: Some(auth.clone()),
        uri: request.uri().clone(),
        headers: request.headers().clone(),
        host: None,
        client_host: None,
        event_recorder: None,
        tasks: None,
    }
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0)
}

async fn serve_once_with(
    listener: &TcpListener,
    status: &str,
    answer: &'static str,
) -> (String, String) {
    let (mut socket, _peer) = listener.accept().await.unwrap();
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];
    let (head_end, length) = loop {
        let read = socket.read(&mut chunk).await.unwrap();
        assert!(read > 0, "the request completes before the socket closes");
        received.extend_from_slice(&chunk[..read]);
        let Some(head_end) = received.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8(received[..head_end].to_vec()).unwrap();
        let length = content_length(&head);
        if received.len() >= head_end.saturating_add(4).saturating_add(length) {
            break (head_end, length);
        }
    };
    let head = String::from_utf8(received[..head_end].to_vec()).unwrap();
    let body_start = head_end.saturating_add(4);
    let body = String::from_utf8(received[body_start..body_start.saturating_add(length)].to_vec())
        .unwrap();
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
    (head, body)
}

struct RecordedFailure {
    message: String,
    status: Option<u16>,
    error_type: Option<String>,
    model: String,
}

// record the hook calls the handler makes, and fail the pre-call when asked
struct SpyHooks {
    fail_pre_call: Option<ProxyException>,
    pre_calls: Mutex<Vec<String>>,
    failures: Mutex<Vec<RecordedFailure>>,
}

#[async_trait]
impl RealtimeSecretHooks for SpyHooks {
    async fn pre_call_hook(&self, call: PreCallCall<'_>) -> Result<JsonObject, HookError> {
        {
            let mut pre_calls = self.pre_calls.lock().unwrap();
            pre_calls.push(call.call_type.to_owned());
        };
        let Some(exception) = self.fail_pre_call.as_ref() else {
            return Ok(call.data.clone());
        };
        Err(HookError::Proxy(Box::new(exception.clone())))
    }

    async fn post_call_failure_hook(&self, call: FailureCall<'_>) -> Result<(), HookError> {
        let model = call
            .data
            .get("model")
            .and_then(text)
            .unwrap_or_default()
            .to_owned();
        let recorded = RecordedFailure {
            message: call.exception.message.clone(),
            status: call.exception.status,
            error_type: call.exception.proxy.map(|proxy| proxy.error_type.clone()),
            model,
        };
        self.failures.lock().unwrap().push(recorded);
        Ok(())
    }
}

fn forbidden() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("model is not allowed"),
        error_type: String::from("permission_error"),
        param: Some(String::from("model")),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn upstream(status: u16, body: &'static [u8]) -> response::UpstreamAnswer {
    response::UpstreamAnswer {
        status,
        body: body.to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    }
}

fn answer(raised: Raised, route: Route) -> Response {
    exception_response(&raised.into_proxy(route))
}

async fn post_flow(server_config: &Config, body: &str) -> (StatusCode, Json) {
    let server = state_for(server_config);
    let auth = caller("{}");
    let mut incoming = request(body);
    incoming.extensions_mut().insert(Arc::clone(&server));
    incoming.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &incoming);
    let route_state = Arc::new(RouteState::new(&server, Arc::new(PassThroughHooks)));
    let response = Box::pin(route_flow::secret_route(
        State(route_state),
        intake,
        incoming,
    ))
    .await;
    read_json(response).await
}

pub(super) struct Exchange {
    pub(super) head: String,
    sent: String,
    pub(super) status: StatusCode,
    body: Json,
    state: Arc<RouteState>,
}

// the server under test and the socket its configured deployments point at
pub(super) struct Served {
    pub(super) server: Arc<ServerState>,
    pub(super) listener: TcpListener,
}

async fn exchange(
    serve: fn(u16) -> Config,
    path: &str,
    auth_fields: &str,
    body: &str,
    reply: (&'static str, &'static str),
) -> Exchange {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = state_for(&serve(port));
    exchange_on(&Served { server, listener }, path, auth_fields, body, reply).await
}

pub(super) async fn exchange_on(
    served: &Served,
    path: &str,
    auth_fields: &str,
    body: &str,
    reply: (&'static str, &'static str),
) -> Exchange {
    let (reply_status, reply_body) = reply;
    let Served { server, listener } = served;
    if server.shared.router.get().is_none() {
        assert!(install_router(server, false));
    }
    let auth = caller(auth_fields);
    let route_state = Arc::new(RouteState::new(server, Arc::new(PassThroughHooks)));
    let mut incoming = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    incoming.extensions_mut().insert(Arc::clone(server));
    incoming.extensions_mut().insert(auth.clone());
    let intake = intake_call(server, &auth, &incoming);
    let dispatched = Arc::clone(&route_state);
    let (response, provider_reply) = tokio::join!(
        Box::pin(route_flow::secret_route(
            State(dispatched),
            intake,
            incoming
        )),
        timeout(
            Duration::from_secs(5),
            serve_once_with(listener, reply_status, reply_body)
        )
    );
    let (head, sent) = provider_reply.unwrap();
    assert!(!response.headers().contains_key("x-litellm-version"));
    assert!(!response.headers().contains_key("x-litellm-response-cost"));
    let (status, forwarded) = read_json(response).await;
    Exchange {
        head,
        sent,
        status,
        body: forwarded,
        state: route_state,
    }
}

// Every alias of both endpoints is mounted once and asks for a key before it reads a body
#[rstest]
#[case::v1_client_secrets("/v1/realtime/client_secrets")]
#[case::alias_client_secrets("/realtime/client_secrets")]
#[case::openai_client_secrets("/openai/v1/realtime/client_secrets")]
#[case::v1_transcription_sessions("/v1/realtime/transcription_sessions")]
#[case::alias_transcription_sessions("/realtime/transcription_sessions")]
#[case::openai_transcription_sessions("/openai/v1/realtime/transcription_sessions")]
#[tokio::test]
async fn secret_route_aliases(#[case] path: &str) {
    let server = state_for(&empty_config());
    let application = mount_with_hooks(&server, Arc::new(PassThroughHooks));
    let response = application
        .clone()
        .oneshot(Request::post(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("auth_error"),
        "{path}"
    );
    let missing = application
        .clone()
        .oneshot(
            Request::post("/v1/realtime/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let wrong_method = application
        .oneshot(
            Request::get(CLIENT_SECRETS_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
}

// The whole client-secrets handler against a provider on a socket: route, forward and seal
#[tokio::test]
async fn client_secret_route_reaches_the_provider() {
    let exchange = exchange(
        served_models,
        CLIENT_SECRETS_PATH,
        r#"{"user_id":"u1"}"#,
        r#"{"model":"gpt-realtime"}"#,
        ("200 OK", r#"{"value":"eph_abc","expires_at":1234}"#),
    )
    .await;
    assert!(
        exchange.head.contains("/v1/realtime/client_secrets"),
        "{}",
        exchange.head
    );
    let sent: Json = serde_json::from_str(&exchange.sent).unwrap();
    assert_eq!(text(at(&sent, &["session", "type"])), Some("realtime"));
    assert_eq!(text(at(&sent, &["session", "model"])), Some("gpt-realtime"));
    assert_eq!(exchange.status, StatusCode::OK);
    let cipher = stored_cipher(exchange.state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, text(at(&exchange.body, &["value"])).unwrap());
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("eph_abc"));
    assert_eq!(text(at(&payload, &["model_id"])), Some("gpt-realtime"));
    assert_eq!(text(at(&payload, &["user_id"])), Some("u1"));
}

// The whole transcription handler against a provider on a socket: forward, route and seal
#[tokio::test]
async fn transcription_route_reaches_the_provider() {
    let exchange = exchange(
        served_models,
        TRANSCRIPTION_SESSIONS_PATH,
        "{}",
        r#"{"model":"speech-realtime","input_audio_transcription":{"model":"whisper-1","language":"en"}}"#,
        ("200 OK", r#"{"client_secret":{"value":"eph_tr","expires_at":99}}"#),
    )
    .await;
    assert!(
        exchange
            .head
            .contains("/v1/realtime/transcription_sessions"),
        "{}",
        exchange.head
    );
    assert!(exchange.head.to_lowercase().contains("x-tenant: speech"));
    let sent: Json = serde_json::from_str(&exchange.sent).unwrap();
    assert_eq!(at(&sent, &["model"]), &Json::Null);
    assert_eq!(
        text(at(&sent, &["input_audio_transcription", "model"])),
        Some("gpt-4o-transcribe")
    );
    assert_eq!(
        text(at(&sent, &["input_audio_transcription", "language"])),
        Some("en")
    );
    assert_eq!(exchange.status, StatusCode::OK);
    let cipher = stored_cipher(exchange.state.server.config.general_settings.cipher.clone());
    let payload = open_token(
        &cipher,
        text(at(&exchange.body, &["client_secret", "value"])).unwrap(),
    );
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("eph_tr"));
    assert_eq!(text(at(&payload, &["model_id"])), Some("speech-realtime"));
    assert_eq!(text(at(&payload, &["session_type"])), Some("transcription"));
}

// A transcription request that names only an empty model falls back to the whisper default
#[tokio::test]
async fn transcription_empty_model_uses_the_default() {
    let exchange = exchange(
        served_models,
        TRANSCRIPTION_SESSIONS_PATH,
        "{}",
        r#"{"input_audio_transcription":{"model":""}}"#,
        ("200 OK", r#"{"client_secret":{"value":"eph_w"}}"#),
    )
    .await;
    assert!(
        exchange
            .head
            .to_lowercase()
            .contains("x-tenant: default-speech")
    );
    let sent: Json = serde_json::from_str(&exchange.sent).unwrap();
    assert_eq!(at(&sent, &["model"]), &Json::Null);
    assert_eq!(
        text(at(&sent, &["input_audio_transcription", "model"])),
        Some("gpt-4o-transcribe")
    );
    assert_eq!(exchange.status, StatusCode::OK);
}

// B1010 turns a provider status of 400 or more into the route's mapped exception
#[tokio::test]
async fn client_secret_provider_error_is_the_mapped_exception() {
    let exchange = exchange(
        served_models,
        CLIENT_SECRETS_PATH,
        "{}",
        r#"{"model":"gpt-realtime"}"#,
        ("400 Bad Request", r#"{"error":{"message":"bad key"}}"#),
    )
    .await;
    assert!(
        exchange.head.contains("/v1/realtime/client_secrets"),
        "{}",
        exchange.head
    );
    assert_eq!(exchange.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text(at(&exchange.body, &["error", "type"])),
        Some("invalid_request_error")
    );
    assert_eq!(text(at(&exchange.body, &["error", "code"])), Some("400"));
    assert_eq!(at(&exchange.body, &["error", "param"]), &Json::Null);
    let message = text(at(&exchange.body, &["error", "message"])).unwrap();
    assert!(message.contains("bad key"), "{message}");
}

// A body that is not JSON answers the route's mapped 500 with the reader's message
#[tokio::test]
async fn secret_route_rejects_a_body_that_is_not_json() {
    let (status, body) = post_flow(&models(), "not json").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&body, &["error", "message"])),
        Some("the request body is not valid JSON")
    );
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("internal_server_error")
    );
    assert_eq!(text(at(&body, &["error", "code"])), Some("500"));
    assert_eq!(at(&body, &["error", "param"]), &Json::Null);
}

// A typed field of the wrong type answers the route's mapped 500 with the decoder's message
#[tokio::test]
async fn secret_route_rejects_invalid_typed_fields() {
    let (status, body) = post_flow(&models(), r#"{"model":5}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("internal_server_error")
    );
    assert_eq!(text(at(&body, &["error", "code"])), Some("500"));
    assert_eq!(at(&body, &["error", "param"]), &Json::Null);
    assert!(text(at(&body, &["error", "message"])).is_some_and(|message| !message.is_empty()));
}

// A non-200 provider answer passes through, and a post-200 parse failure answers the internal 500
#[tokio::test]
async fn secret_route_failure_boundaries() {
    let state = RouteState::new(&state_for(&models()), Arc::new(PassThroughHooks));
    let auth = caller("{}");
    let created = response::answer(
        &state,
        &auth,
        upstream(201, br#"{"raw":true}"#),
        Route::ClientSecret,
    );
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(
        created.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(read(created).await.1, br#"{"raw":true}"#.to_vec());
    let failed = response::answer(
        &state,
        &auth,
        upstream(500, br#"{"error":"upstream"}"#),
        Route::Transcription,
    );
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(read(failed).await.1, br#"{"error":"upstream"}"#.to_vec());
    let not_an_object = response::answer(&state, &auth, upstream(200, b"[]"), Route::ClientSecret);
    let (not_an_object_status, not_an_object_body) = read_json(not_an_object).await;
    assert_eq!(not_an_object_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&not_an_object_body, &["error", "type"])),
        Some("internal_server_error")
    );
    let (internal_status, internal_body) = read_json(internal_answer()).await;
    assert_eq!(internal_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&internal_body, &["error", "message"])),
        Some("Internal server error")
    );
}

// An HTTPException-shaped failure takes the message its route extracts, over the status mapping
#[tokio::test]
async fn http_failures_take_the_route_specific_message() {
    let limited = Raised::Other {
        message: String::from("blocked"),
        status: Some(429_u16),
    };
    let (status, body) = read_json(answer(limited, Route::ClientSecret)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(text(at(&body, &["error", "message"])), Some("blocked"));
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("rate_limit_error")
    );
    assert_eq!(text(at(&body, &["error", "code"])), Some("429"));
    assert_eq!(at(&body, &["error", "param"]), &Json::Null);
    let http = Raised::Http {
        status: 400,
        detail: String::from("bad body"),
    };
    let (_, client_body) = read_json(answer(http, Route::ClientSecret)).await;
    assert_eq!(
        text(at(&client_body, &["error", "message"])),
        Some("400: bad body")
    );
    assert_eq!(
        text(at(&client_body, &["error", "type"])),
        Some("invalid_request_error")
    );
    let transcription_http = Raised::Http {
        status: 400,
        detail: String::from("bad body"),
    };
    let (_, transcription_body) = read_json(answer(transcription_http, Route::Transcription)).await;
    assert_eq!(
        text(at(&transcription_body, &["error", "message"])),
        Some("bad body")
    );
}

// A ProxyException keeps its own status, type and param through the answer
#[tokio::test]
async fn proxy_failures_keep_their_exception() {
    let proxied = Raised::Proxy(Box::new(forbidden()));
    let (status, body) = read_json(answer(proxied, Route::ClientSecret)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("permission_error")
    );
    assert_eq!(text(at(&body, &["error", "param"])), Some("model"));
}

// A hook failure is answered with its own message through the same mapping
#[tokio::test]
async fn hook_failures_answer_their_message() {
    let hooked = Raised::hook(HookError::Other {
        message: String::from("hook broke"),
    });
    let (status, body) = read_json(answer(hooked, Route::Transcription)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text(at(&body, &["error", "message"])), Some("hook broke"));
}

// A pre-call hook failure runs the failure hook and answers its exception
#[tokio::test]
async fn pre_call_failure_runs_the_failure_hook() {
    let server = state_for(&models());
    let auth = caller("{}");
    let spy = Arc::new(SpyHooks {
        fail_pre_call: Some(forbidden()),
        pre_calls: Mutex::new(Vec::new()),
        failures: Mutex::new(Vec::new()),
    });
    let hooks: Arc<dyn RealtimeSecretHooks> = Arc::<SpyHooks>::clone(&spy);
    let handler_state = Arc::new(RouteState::new(&server, hooks));
    let mut incoming = request(r#"{"model":"gpt-realtime"}"#);
    incoming.extensions_mut().insert(Arc::clone(&server));
    incoming.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &incoming);
    let spy_response = Box::pin(route_flow::secret_route(
        State(handler_state),
        intake,
        incoming,
    ))
    .await;
    let (spy_status, spy_body) = read_json(spy_response).await;
    assert_eq!(spy_status, StatusCode::FORBIDDEN);
    assert_eq!(
        text(at(&spy_body, &["error", "message"])),
        Some("model is not allowed")
    );
    let pre_calls = spy.pre_calls.lock().unwrap();
    assert_eq!(pre_calls.len(), 1);
    assert_eq!(pre_calls[0], "acreate_realtime_client_secret");
    drop(pre_calls);
    let failures = spy.failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].message, "model is not allowed");
    assert_eq!(failures[0].status, None);
    assert_eq!(failures[0].error_type.as_deref(), Some("permission_error"));
    assert_eq!(failures[0].model, "gpt-realtime");
}

async fn denied_transcription() -> (Json, Arc<SpyHooks>) {
    let server = state_for(&served_models(9));
    let auth = caller(r#"{"models":["gpt-realtime"]}"#);
    let spy = Arc::new(SpyHooks {
        fail_pre_call: None,
        pre_calls: Mutex::new(Vec::new()),
        failures: Mutex::new(Vec::new()),
    });
    let hooks: Arc<dyn RealtimeSecretHooks> = Arc::<SpyHooks>::clone(&spy);
    let handler_state = Arc::new(RouteState::new(&server, hooks));
    let mut incoming = Request::post(TRANSCRIPTION_SESSIONS_PATH)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"speech-realtime"}"#))
        .unwrap();
    incoming.extensions_mut().insert(Arc::clone(&server));
    incoming.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &incoming);
    let response = Box::pin(route_flow::secret_route(
        State(handler_state),
        intake,
        incoming,
    ))
    .await;
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    (body, spy)
}

// A transcription model outside the key's allowlist is refused before any provider work
#[tokio::test]
async fn transcription_route_denies_a_model_the_key_cannot_use() {
    let (body, spy) = denied_transcription().await;
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("key_model_access_denied")
    );
    assert_eq!(text(at(&body, &["error", "param"])), Some("model"));
    assert_eq!(text(at(&body, &["error", "code"])), Some("403"));
    assert_eq!(
        text(at(&body, &["error", "message"])),
        Some(model_denied_client_message("speech-realtime").as_str())
    );
    assert!(
        spy.pre_calls.lock().unwrap().is_empty(),
        "the denial runs before the pre-call hook"
    );
    let failures = spy.failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].error_type.as_deref(),
        Some("key_model_access_denied")
    );
    assert_eq!(
        failures[0].message,
        model_denied_client_message("speech-realtime")
    );
}

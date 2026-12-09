use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::types::Config;
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_TRANSCRIPTION_MODEL, RealtimeSessionType,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use crate::api::request_intake::IntakeCaller;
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

async fn serve_once(listener: TcpListener, answer: &'static str) -> (String, String) {
    serve_once_with(listener, "200 OK", answer).await
}

async fn serve_once_with(
    listener: TcpListener,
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
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if received.len() >= head_end + 4 + length {
            break (head_end, length);
        }
    };
    let head = String::from_utf8(received[..head_end].to_vec()).unwrap();
    let body = String::from_utf8(received[head_end + 4..head_end + 4 + length].to_vec()).unwrap();
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
    (head, body)
}

// record the hook calls the handler makes, and fail the pre-call when asked
#[derive(Default)]
struct SpyHooks {
    fail_pre_call: Option<ProxyException>,
    pre_calls: Mutex<Vec<String>>,
    failures: Mutex<Vec<(String, Option<u16>, String)>>,
}

#[async_trait]
impl RealtimeSecretHooks for SpyHooks {
    async fn pre_call_hook(&self, call: PreCallCall<'_>) -> Result<JsonObject, HookError> {
        self.pre_calls
            .lock()
            .unwrap()
            .push(call.call_type.to_owned());
        match &self.fail_pre_call {
            Some(exception) => Err(HookError::Proxy(Box::new(exception.clone()))),
            None => Ok(call.data.clone()),
        }
    }

    async fn post_call_failure_hook(&self, call: FailureCall<'_>) -> Result<(), HookError> {
        let mut failures = self.failures.lock().unwrap();
        failures.push((
            call.exception.message.clone(),
            call.exception.status,
            call.data
                .get("model")
                .and_then(text)
                .unwrap_or_default()
                .to_owned(),
        ));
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
    let response = route_flow::secret_route(State(route_state), intake, incoming).await;
    read_json(response).await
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = state_for(&served_models(port));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let route_state = Arc::new(RouteState::new(&server, Arc::new(PassThroughHooks)));
    let mut request = request(r#"{"model":"gpt-realtime"}"#);
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &request);
    let dispatched = Arc::clone(&route_state);
    let (response, provider_reply) = tokio::join!(
        route_flow::secret_route(State(dispatched), intake, request),
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_once(listener, r#"{"value":"eph_abc","expires_at":1234}"#)
        )
    );
    let (head, sent) = provider_reply.unwrap();
    assert!(head.contains("/v1/realtime/client_secrets"), "{head}");
    let sent_json: Json = serde_json::from_str(&sent).unwrap();
    assert_eq!(text(at(&sent_json, &["session", "type"])), Some("realtime"));
    assert_eq!(
        text(at(&sent_json, &["session", "model"])),
        Some("gpt-realtime")
    );
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, text(at(&body, &["value"])).unwrap());
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("eph_abc"));
    assert_eq!(text(at(&payload, &["model_id"])), Some("gpt-realtime"));
    assert_eq!(text(at(&payload, &["user_id"])), Some("u1"));
}

// The whole transcription handler against a provider on a socket: forward, route and seal
#[tokio::test]
async fn transcription_route_reaches_the_provider() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = state_for(&served_models(port));
    let auth = caller("{}");
    let route_state = Arc::new(RouteState::new(&server, Arc::new(PassThroughHooks)));
    let mut request = Request::post(TRANSCRIPTION_SESSIONS_PATH)
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"speech-realtime","input_audio_transcription":{"model":"whisper-1","language":"en"}}"#,
        ))
        .unwrap();
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &request);
    let dispatched = Arc::clone(&route_state);
    let (response, provider_reply) = tokio::join!(
        route_flow::secret_route(State(dispatched), intake, request),
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_once(
                listener,
                r#"{"client_secret":{"value":"eph_tr","expires_at":99}}"#
            )
        )
    );
    let (head, sent) = provider_reply.unwrap();
    assert!(
        head.contains("/v1/realtime/transcription_sessions"),
        "{head}"
    );
    let sent_json: Json = serde_json::from_str(&sent).unwrap();
    assert_eq!(at(&sent_json, &["model"]), &Json::Null);
    assert_eq!(
        text(at(&sent_json, &["input_audio_transcription", "model"])),
        Some("gpt-4o-transcribe")
    );
    assert_eq!(
        text(at(&sent_json, &["input_audio_transcription", "language"])),
        Some("en")
    );
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let payload = open_token(
        &cipher,
        text(at(&body, &["client_secret", "value"])).unwrap(),
    );
    assert_eq!(text(at(&payload, &["ephemeral_key"])), Some("eph_tr"));
    assert_eq!(text(at(&payload, &["model_id"])), Some("speech-realtime"));
    assert_eq!(text(at(&payload, &["session_type"])), Some("transcription"));
}

// A transcription request that names only an empty model falls back to the whisper default
#[tokio::test]
async fn transcription_empty_model_uses_the_default() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = state_for(&config(&format!(
        "model_list:
  - model_name: {DEFAULT_TRANSCRIPTION_MODEL}
    litellm_params:
      model: openai/gpt-4o-transcribe
      api_key: upstream-key
      api_base: http://127.0.0.1:{port}
"
    )));
    let auth = caller("{}");
    let route_state = Arc::new(RouteState::new(&server, Arc::new(PassThroughHooks)));
    let mut request = Request::post(TRANSCRIPTION_SESSIONS_PATH)
        .header("content-type", "application/json")
        .body(Body::from(r#"{"input_audio_transcription":{"model":""}}"#))
        .unwrap();
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &request);
    let dispatched = Arc::clone(&route_state);
    let (response, provider_reply) = tokio::join!(
        route_flow::secret_route(State(dispatched), intake, request),
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_once(listener, r#"{"client_secret":{"value":"eph_w"}}"#)
        )
    );
    let (_head, sent) = provider_reply.unwrap();
    let sent_json: Json = serde_json::from_str(&sent).unwrap();
    assert_eq!(at(&sent_json, &["model"]), &Json::Null);
    assert_eq!(
        text(at(&sent_json, &["input_audio_transcription", "model"])),
        Some("gpt-4o-transcribe")
    );
    let (status, _body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
}

// B1010 turns a provider status of 400 or more into the route's mapped exception
#[tokio::test]
async fn client_secret_provider_error_is_the_mapped_exception() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = state_for(&served_models(port));
    let auth = caller("{}");
    let route_state = Arc::new(RouteState::new(&server, Arc::new(PassThroughHooks)));
    let mut request = request(r#"{"model":"gpt-realtime"}"#);
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &request);
    let dispatched = Arc::clone(&route_state);
    let (response, provider_reply) = tokio::join!(
        route_flow::secret_route(State(dispatched), intake, request),
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_once_with(
                listener,
                "400 Bad Request",
                r#"{"error":{"message":"bad key"}}"#
            )
        )
    );
    let (head, _sent) = provider_reply.unwrap();
    assert!(head.contains("/v1/realtime/client_secrets"), "{head}");
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text(at(&body, &["error", "type"])),
        Some("invalid_request_error")
    );
    assert_eq!(text(at(&body, &["error", "code"])), Some("400"));
    assert_eq!(at(&body, &["error", "param"]), &Json::Null);
    let message = text(at(&body, &["error", "message"])).unwrap();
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

// Every failure branch between the provider answer and the handler's answer
#[tokio::test]
async fn secret_route_failure_boundaries() {
    let server = state_for(&models());
    let route_state = Arc::new(RouteState::new(&server, Arc::new(PassThroughHooks)));
    let auth = caller("{}");

    let created = response::UpstreamAnswer {
        status: 201,
        body: b"{\"raw\":true}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let created_response = response::answer(&route_state, &auth, created, Route::ClientSecret);
    assert_eq!(created_response.status(), StatusCode::CREATED);
    assert_eq!(
        created_response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(read(created_response).await.1, b"{\"raw\":true}".to_vec());
    let failed = response::UpstreamAnswer {
        status: 500,
        body: b"{\"error\":\"upstream\"}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let failed_response = response::answer(&route_state, &auth, failed, Route::Transcription);
    assert_eq!(failed_response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        read(failed_response).await.1,
        b"{\"error\":\"upstream\"}".to_vec()
    );

    let not_an_object = response::UpstreamAnswer {
        status: 200,
        body: b"[]".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (not_an_object_status, not_an_object_body) = read_json(response::answer(
        &route_state,
        &auth,
        not_an_object,
        Route::ClientSecret,
    ))
    .await;
    assert_eq!(not_an_object_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&not_an_object_body, &["error", "type"])),
        Some("internal_server_error")
    );

    let limited = Raised::Other {
        message: String::from("blocked"),
        status: Some(429_u16),
    };
    let (limited_status, limited_body) = read_json(answer(limited, Route::ClientSecret)).await;
    assert_eq!(limited_status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        text(at(&limited_body, &["error", "message"])),
        Some("blocked")
    );
    assert_eq!(
        text(at(&limited_body, &["error", "type"])),
        Some("rate_limit_error")
    );
    assert_eq!(text(at(&limited_body, &["error", "code"])), Some("429"));
    assert_eq!(at(&limited_body, &["error", "param"]), &Json::Null);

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

    let proxied = Raised::Proxy(Box::new(forbidden()));
    let (proxy_status, proxy_body) = read_json(answer(proxied, Route::ClientSecret)).await;
    assert_eq!(proxy_status, StatusCode::FORBIDDEN);
    assert_eq!(
        text(at(&proxy_body, &["error", "type"])),
        Some("permission_error")
    );
    assert_eq!(text(at(&proxy_body, &["error", "param"])), Some("model"));
    let hooked = Raised::hook(HookError::Other {
        message: String::from("hook broke"),
    });
    let (hooked_status, hooked_body) = read_json(answer(hooked, Route::Transcription)).await;
    assert_eq!(hooked_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&hooked_body, &["error", "message"])),
        Some("hook broke")
    );
    let (internal_status, internal_body) = read_json(internal_answer()).await;
    assert_eq!(internal_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(at(&internal_body, &["error", "message"])),
        Some("Internal server error")
    );

    let spy = Arc::new(SpyHooks {
        fail_pre_call: Some(forbidden()),
        pre_calls: Mutex::new(Vec::new()),
        failures: Mutex::new(Vec::new()),
    });
    let handler_state = Arc::new(RouteState::new(&server, spy.clone()));
    let mut request = request(r#"{"model":"gpt-realtime"}"#);
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &request);
    let spy_response = route_flow::secret_route(State(handler_state), intake, request).await;
    let (spy_status, spy_body) = read_json(spy_response).await;
    assert_eq!(spy_status, StatusCode::FORBIDDEN);
    assert_eq!(
        text(at(&spy_body, &["error", "message"])),
        Some("model is not allowed")
    );
    let pre_calls = spy.pre_calls.lock().unwrap();
    assert_eq!(pre_calls.len(), 1);
    assert_eq!(pre_calls[0], "acreate_realtime_client_secret");
    let failures = spy.failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, Some(403));
    assert_eq!(failures[0].2, "gpt-realtime");
}

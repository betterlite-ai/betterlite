#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::realtime_contracts::records::{
    RealtimeClientSecretRequest, TranscriptionSessionRequest,
};
use betterlite_core::api::realtime_ephemeral_ids::prepare::{
    PreparedSession, SessionGrantRequest, SessionModelGrant,
};
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_REALTIME_MODEL, DEFAULT_TRANSCRIPTION_MODEL, RealtimeSessionType,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::{DecryptPolicy, FailureLog, FailureValue, StoredValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use crate::api::request_intake::IntakeCaller;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::cache_settings_read::route::stored_cipher;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

use super::client_secret;
use super::errors::{Raised, Route, internal_answer};
use super::grants::RouteGrants;
use super::hooks::{
    FailureCall, HookError, JsonObject, PassThroughHooks, PreCallCall, RealtimeSecretHooks,
};
use super::response::{self, UpstreamAnswer};
use super::state::RouteState;
use super::transcription;
use super::{CLIENT_SECRETS_PATH, TRANSCRIPTION_SESSIONS_PATH, mount};

const OPEN: DecryptPolicy = DecryptPolicy {
    log: FailureLog::Debug,
    value: FailureValue::Original,
};

const ALL_PATHS: [&str; 6] = [
    "/v1/realtime/client_secrets",
    "/realtime/client_secrets",
    "/openai/v1/realtime/client_secrets",
    "/v1/realtime/transcription_sessions",
    "/realtime/transcription_sessions",
    "/openai/v1/realtime/transcription_sessions",
];

const MODELS: &str = "model_list:
  - model_name: gpt-realtime
    litellm_params:
      model: openai/gpt-realtime
      api_key: upstream-key
      api_base: http://127.0.0.1:9
  - model_name: speech-realtime
    litellm_params:
      model: openai/gpt-4o-transcribe
      api_key: upstream-key
      api_base: http://127.0.0.1:9
";

fn config(source: &str) -> Config {
    let mut config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    config.general_settings.cipher.signing_key =
        Some(SecretString::from("b1126-test-key".to_owned()));
    config
}

fn models() -> Config {
    config(MODELS)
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

fn caller(fields: &str) -> crate::auth::auth_identity::AuthContext {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap();
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.source_key = SourceKey(Some(key));
    crate::auth::auth_identity::AuthContext { principal }
}

fn rule_with_key(fields: &str) -> EntityModelRule {
    let context = caller(fields);
    EntityModelRule {
        key: context.principal.source_key.0,
        user: None,
        org: None,
        model: RequestedModels::One(String::from("hinted")),
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        teams: None,
        projects: None,
        member_checks: Arc::new(TeamBudgetRule::default()),
        now: || 0.0_f64,
    }
}

fn request(body: &str) -> Request<Body> {
    Request::post(CLIENT_SECRETS_PATH)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn read(response: Response) -> (StatusCode, Vec<u8>) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

async fn read_json(response: Response) -> (StatusCode, serde_json::Value) {
    let (status, bytes) = read(response).await;
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn serve_once(listener: TcpListener, answer: &'static str) -> (String, String) {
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
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
    (head, body)
}

fn intake_call(
    server: &Arc<ServerState>,
    auth: &crate::auth::auth_identity::AuthContext,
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

fn open_token(cipher: &DbCipher, token: &str) -> serde_json::Value {
    let stored = StoredValue::<()>::Text(SecretString::from(token.to_owned()));
    let opened = cipher
        .decrypt_value(stored, "value", OPEN)
        .expect("the sealed token opens");
    let StoredValue::Text(plain) = opened else {
        panic!("a sealed token opens as text");
    };
    serde_json::from_str(plain.expose_secret()).unwrap()
}

// record what the handler hands its failure hook, and fail the pre-call when asked
#[derive(Default)]
struct SpyHooks {
    fail_pre_call: Option<ProxyException>,
    failures: Mutex<Vec<(String, Option<u16>, String)>>,
}

#[async_trait]
impl RealtimeSecretHooks for SpyHooks {
    async fn pre_call_hook(&self, call: PreCallCall<'_>) -> Result<JsonObject, HookError> {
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
                .and_then(|model| match model {
                    Json::Text(text) => Some(text.clone()),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Number(_)
                    | Json::List(_)
                    | Json::Object(_) => None,
                })
                .unwrap_or_default(),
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

// Every alias of both endpoints is mounted once and asks for a key before it reads a body
#[tokio::test]
async fn secret_route_aliases() {
    let server = state_for(&empty_config());
    let application = mount(&server);
    for path in ALL_PATHS {
        let response = application
            .clone()
            .oneshot(Request::post(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (status, body) = read_json(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(body["error"]["type"], "auth_error", "{path}");
    }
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

// B1012's authorization and B014's model pick over the configured groups
#[tokio::test]
async fn secret_authorized_models() {
    let server = state_for(&models());
    let auth = caller(r#"{"models":["gpt-realtime"]}"#);
    let rule = rule_with_key(r#"{"models":["gpt-realtime"]}"#);
    let grants = RouteGrants {
        rule: Some(&rule),
        token: None,
        max_recurse_depth: 5,
    };
    grants.authorize_model("gpt-realtime").await.unwrap();
    let denied = grants.authorize_model("speech-realtime").await.unwrap_err();
    assert_eq!(denied.error_type, "permission_error");
    assert_eq!(denied.param.as_deref(), Some("model"));
    assert_eq!(denied.message, "model is not allowed");
    let grant_request = SessionGrantRequest {
        model: "speech-realtime",
        llm_model_list: None,
        principal: &auth.principal,
        router: None::<&()>,
    };
    let denied = <RouteGrants<'_> as SessionModelGrant<()>>::authorize(&grants, &grant_request)
        .await
        .unwrap_err();
    assert_eq!(denied.param.as_deref(), Some("model"));
    let unrouted = RouteGrants {
        rule: None,
        token: None,
        max_recurse_depth: 5,
    };
    unrouted.authorize_model("speech-realtime").await.unwrap();
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let chosen = super::call::choose(
        &route_state,
        "gpt-realtime",
        "acreate_realtime_client_secret",
    )
    .unwrap();
    assert_eq!(chosen.litellm_model, "openai/gpt-realtime");
    assert_eq!(chosen.api_base.as_deref(), Some("http://127.0.0.1:9"));
    let unknown = super::call::choose(
        &route_state,
        "speech-realtime",
        "acreate_realtime_transcription_session",
    )
    .unwrap();
    assert_eq!(unknown.litellm_model, "openai/gpt-4o-transcribe");
    let Err(absent) = super::call::choose(
        &route_state,
        "no-such-model",
        "acreate_realtime_client_secret",
    ) else {
        panic!("a missing deployment is the route_request answer");
    };
    let Raised::Other { message, status } = absent else {
        panic!("a missing deployment is the route_request answer");
    };
    assert!(message.contains("Invalid model name passed in model=no-such-model"));
    assert_eq!(status, Some(400_u16));
}

// The client-secrets handler's data defaults and the sealed token payload of its 200 answer
#[tokio::test]
async fn client_secret_token_wrapping() {
    let server = state_for(&models());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let auth = caller(r#"{"user_id":"u1","team_id":"t1"}"#);

    let root_model: RealtimeClientSecretRequest =
        serde_json::from_value(json!({"model": "gpt-realtime"})).unwrap();
    let prepared = PreparedSession {
        model: String::from("gpt-realtime"),
        session: None,
        session_type: RealtimeSessionType::Realtime,
    };
    let data = client_secret::data(&root_model, &prepared);
    assert_eq!(
        serde_json::to_value(Json::Object(data)).unwrap(),
        json!({"model":"gpt-realtime","session":{"type":"realtime","model":"gpt-realtime"}})
    );
    let bare: RealtimeClientSecretRequest = serde_json::from_str("{}").unwrap();
    let empty = client_secret::data(&bare, &prepared);
    assert!(!empty.contains_key("session"));
    let expiry: RealtimeClientSecretRequest =
        serde_json::from_str(r#"{"expires_after":{"anchor":null,"seconds":10}}"#).unwrap();
    let expiring = client_secret::data(&expiry, &prepared);
    assert_eq!(
        serde_json::to_value(Json::Object(expiring)).unwrap(),
        json!({"model":"gpt-realtime","expires_after":{"seconds":10}})
    );

    let answer = UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({
            "value": "eph_abc",
            "expires_at": 1234,
            "session": {"type":"realtime","client_secret":{"value":"eph_abc","expires_at":1234}}
        }))
        .unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (status, body) = read_json(response::client_secret(&route_state, &auth, answer)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["expires_at"], 1234);
    let token = body["value"].as_str().unwrap();
    assert_ne!(token, "eph_abc");
    assert_eq!(body["session"]["client_secret"]["value"], token);
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, token);
    assert_eq!(payload["ephemeral_key"], "eph_abc");
    assert_eq!(payload["model_id"], "gpt-realtime");
    assert_eq!(payload["user_id"], "u1");
    assert_eq!(payload["team_id"], "t1");
    assert_eq!(payload["expires_at"], 1234);
    assert_eq!(payload["session_type"], "realtime");

    let bool_expiry = UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({"value":"eph_b","expires_at":true})).unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (status, body) = read_json(response::client_secret(&route_state, &auth, bool_expiry)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["expires_at"], 1);
    let payload = open_token(&cipher, body["value"].as_str().unwrap());
    assert_eq!(payload["expires_at"], true);

    let absent_value = UpstreamAnswer {
        status: 200,
        body: b"{\"expires_at\":\"77\"}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (status, body) =
        read_json(response::client_secret(&route_state, &auth, absent_value)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["expires_at"], 77);
    let payload = open_token(&cipher, body["value"].as_str().unwrap());
    assert_eq!(payload["ephemeral_key"], "");

    let invalid = UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({"value": 5})).unwrap(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (status, body) = read_json(response::client_secret(&route_state, &auth, invalid)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "Internal server error");
}

// The transcription data forwarding and the sealed token the provider answer is answered with
#[tokio::test]
async fn transcription_token_wrapping() {
    let server = state_for(&models());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body: JsonObject = serde_json::from_value(json!({
        "model": "speech-realtime",
        "input_audio_transcription": {"model":"gpt-4o-transcribe","language":"en"},
        "unknown_field": {"nested": true}
    }))
    .unwrap();
    let data = transcription::data(&body, DEFAULT_TRANSCRIPTION_MODEL);
    assert_eq!(
        serde_json::to_value(Json::Object(data)).unwrap(),
        json!({
            "model": DEFAULT_TRANSCRIPTION_MODEL,
            "transcription_session": {
                "input_audio_transcription": {"model":"gpt-4o-transcribe","language":"en"},
                "unknown_field": {"nested": true}
            }
        })
    );
    let record: TranscriptionSessionRequest =
        serde_json::from_value(json!({"input_audio_transcription":{"model":"gpt-4o-transcribe"}}))
            .unwrap();
    assert_eq!(record.resolved_model(), Some("gpt-4o-transcribe"));
    let empty: TranscriptionSessionRequest = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.resolved_model(), None);

    let answer = UpstreamAnswer {
        status: 200,
        body: serde_json::to_vec(&json!({
            "client_secret": {"value":"eph_tr","expires_at":99},
            "unknown": "kept"
        }))
        .unwrap(),
        model: String::from(DEFAULT_TRANSCRIPTION_MODEL),
        session_type: RealtimeSessionType::Transcription,
    };
    let (status, body) = read_json(response::transcription(&route_state, &auth, answer)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["unknown"], "kept");
    let token = body["client_secret"]["value"].as_str().unwrap();
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, token);
    assert_eq!(payload["ephemeral_key"], "eph_tr");
    assert_eq!(payload["model_id"], DEFAULT_TRANSCRIPTION_MODEL);
    assert_eq!(payload["expires_at"], 99);
    assert_eq!(payload["session_type"], "transcription");
    assert_eq!(payload["user_id"], "u1");
    assert_eq!(payload["team_id"], "");

    let secretless = UpstreamAnswer {
        status: 200,
        body: b"{\"client_secret\":null}".to_vec(),
        model: String::from(DEFAULT_TRANSCRIPTION_MODEL),
        session_type: RealtimeSessionType::Transcription,
    };
    let (status, body) = read_json(response::transcription(&route_state, &auth, secretless)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["client_secret"].is_null());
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
    let (response, served) = tokio::join!(
        super::flow::client_secret_route(State(dispatched), intake, request),
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_once(listener, r#"{"value":"eph_abc","expires_at":1234}"#)
        )
    );
    let (head, sent) = served.unwrap();
    assert!(head.contains("/v1/realtime/client_secrets"), "{head}");
    let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent["session"]["type"], "realtime");
    assert_eq!(sent["session"]["model"], "openai/gpt-realtime");
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, body["value"].as_str().unwrap());
    assert_eq!(payload["ephemeral_key"], "eph_abc");
    assert_eq!(payload["model_id"], "gpt-realtime");
    assert_eq!(payload["user_id"], "u1");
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
        .body(Body::from(r#"{"model":"speech-realtime"}"#))
        .unwrap();
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = intake_call(&server, &auth, &request);
    let dispatched = Arc::clone(&route_state);
    let (response, served) = tokio::join!(
        super::flow::transcription_route(State(dispatched), intake, request),
        tokio::time::timeout(
            Duration::from_secs(5),
            serve_once(
                listener,
                r#"{"client_secret":{"value":"eph_tr","expires_at":99}}"#
            )
        )
    );
    let (head, sent) = served.unwrap();
    assert!(
        head.contains("/v1/realtime/transcription_sessions"),
        "{head}"
    );
    let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent["model"], "speech-realtime");
    assert_eq!(sent["transcription_session"], json!({}));
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::OK);
    let cipher = stored_cipher(route_state.server.config.general_settings.cipher.clone());
    let payload = open_token(&cipher, body["client_secret"]["value"].as_str().unwrap());
    assert_eq!(payload["ephemeral_key"], "eph_tr");
    assert_eq!(payload["model_id"], "speech-realtime");
    assert_eq!(payload["session_type"], "transcription");
}

// Every failure branch between the provider answer and the handler's answer
#[tokio::test]
async fn secret_route_failure_boundaries() {
    let server = state_for(&models());
    let route_state = RouteState::new(&server, Arc::new(PassThroughHooks));
    let auth = caller("{}");

    let created = UpstreamAnswer {
        status: 201,
        body: b"{\"raw\":true}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let response = response::client_secret(&route_state, &auth, created);
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert_eq!(read(response).await.1, b"{\"raw\":true}");
    let failed = UpstreamAnswer {
        status: 500,
        body: b"{\"error\":\"upstream\"}".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let response = response::transcription(&route_state, &auth, failed);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(read(response).await.1, b"{\"error\":\"upstream\"}");

    let not_an_object = UpstreamAnswer {
        status: 200,
        body: b"[]".to_vec(),
        model: String::from("gpt-realtime"),
        session_type: RealtimeSessionType::Realtime,
    };
    let (status, body) =
        read_json(response::client_secret(&route_state, &auth, not_an_object)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["type"], "internal_server_error");

    let limited = Raised::Other {
        message: String::from("blocked"),
        status: Some(429_u16),
    };
    let (status, body) = read_json(limited.answer(Route::ClientSecret)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["message"], "blocked");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "429");
    assert_eq!(body["error"]["param"], serde_json::Value::Null);

    let http = Raised::Http {
        status: 400,
        detail: String::from("bad body"),
    };
    let (_, client_body) = read_json(http.answer(Route::ClientSecret)).await;
    assert_eq!(client_body["error"]["message"], "400: bad body");
    assert_eq!(client_body["error"]["type"], "invalid_request_error");
    let transcription_http = Raised::Http {
        status: 400,
        detail: String::from("bad body"),
    };
    let (_, transcription_body) = read_json(transcription_http.answer(Route::Transcription)).await;
    assert_eq!(transcription_body["error"]["message"], "bad body");

    let proxied = Raised::Proxy(Box::new(forbidden()));
    let (status, body) = read_json(proxied.answer(Route::ClientSecret)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["type"], "permission_error");
    assert_eq!(body["error"]["param"], "model");
    let hooked = Raised::hook(HookError::Other {
        message: String::from("hook broke"),
    });
    let (status, body) = read_json(hooked.answer(Route::Transcription)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "hook broke");
    let (status, body) = read_json(internal_answer()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "Internal server error");

    let spy = Arc::new(SpyHooks {
        fail_pre_call: Some(forbidden()),
        failures: Mutex::new(Vec::new()),
    });
    let handler_state = Arc::new(RouteState::new(&server, spy.clone()));
    let mut request = request("{}");
    request.extensions_mut().insert(Arc::clone(&server));
    request.extensions_mut().insert(auth.clone());
    let intake = IntakeCaller {
        server: Some(Arc::clone(&server)),
        auth: Some(auth),
        uri: request.uri().clone(),
        headers: request.headers().clone(),
        host: None,
        client_host: None,
        event_recorder: None,
        tasks: None,
    };
    let response = super::flow::client_secret_route(State(handler_state), intake, request).await;
    let (status, body) = read_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["message"], "model is not allowed");
    let failures = spy.failures.lock().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1, Some(403));
    assert_eq!(failures[0].2, DEFAULT_REALTIME_MODEL);
}

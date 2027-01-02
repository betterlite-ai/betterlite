#![cfg(test)]

mod router_walk;

use super::resources::Resources;
use super::settings::settings;
use super::{Handshake, denied, mount, synthetic};
use crate::app::inference::pre_call::pre_call_step;
use crate::auth::auth_route_patterns::key_auth::with_key_auth;
use crate::budget_services::tests::support::{cache, counter, seed_spend, services};
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{empty_config, executor_and_shared, router, state_for};
use crate::server::tests::serve_once;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::OriginalUri;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_core::api::realtime_websocket_route::{Cleanup, Query, Templates};
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _, future::join};
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::yield_now;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::{
    Error, Message, Utf8Bytes,
    client::IntoClientRequest as _,
    handshake::{client::Response, server},
    protocol::{CloseFrame, frame::coding::CloseCode},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, accept_async, accept_hdr_async, connect_async,
};
use uuid::Uuid;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
const KEY: (&str, &str) = ("authorization", "Bearer sk-test");
const PROTOCOL: &str = "sec-websocket-protocol";
const URL: &str = "/v1/realtime?model=realtime-a";
const CREATED: &str = r#"{"type":"session.created"}"#;
const UPDATE: &str = r#"{"type":"session.update"}"#;
const GA_UPDATE: &str = r#"{"type":"session.update","session":{"type":"realtime"}}"#;
const LIMIT: Duration = Duration::from_secs(12);

pub(crate) struct CaptureRequest<'call>(pub(crate) &'call mut Option<server::Request>);

impl server::Callback for CaptureRequest<'_> {
    fn on_request(
        self,
        request: &server::Request,
        response: server::Response,
    ) -> Result<server::Response, server::ErrorResponse> {
        *self.0 = Some(request.clone());
        Ok(response)
    }
}

fn gateway_config(base: SocketAddr) -> Config {
    let yaml = format!("general_settings: {{master_key: sk-test}}
litellm_settings: {{gemini_live_defer_setup: true, ssl_verify: false}}
router_settings: {{model_group_alias: {{realtime-alias: realtime-a}}}}
model_list:
  - model_name: live
    litellm_params: {{model: gemini/gemini-2.5-flash, api_base: 'http://{base}', api_key: sk-studio}}
  - model_name: realtime-a
    litellm_params: {{model: openai/realtime-a, api_base: 'http://{base}', api_key: sk-provider}}
  - model_name: live-key
    litellm_params: {{model: openai/realtime-a, api_base: 'http://{base}'}}
  - model_name: gpt-realtime-whisper
    litellm_params: {{model: openai/gpt-realtime-whisper, api_base: 'http://{base}', api_key: sk-whisper}}
");
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap()
}

struct Installs {
    router: Arc<RouterHandle>,
    config: Config,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelReadThrough for Installs {
    async fn attempt_model(&self, model: &str) -> bool {
        self.asked.lock().unwrap().push(model.to_owned());
        let construction = RouterConstruction::default();
        self.router
            .install_from_config(&self.config, false, construction)
            .unwrap()
    }
}

// startup installs the router the session selects through, unless the read-through is to install it on the first miss
fn routed(state: &mut Arc<ServerState>, late: bool) -> Option<Arc<Installs>> {
    if !late {
        let construction = RouterConstruction::default();
        let installed = &state.shared.router;
        assert!(
            installed
                .install_from_config(&state.config, false, construction)
                .unwrap()
        );
        return None;
    }
    let installs = Arc::new(Installs {
        router: Arc::clone(&state.shared.router),
        config: Config::clone(&state.config),
        asked: Mutex::default(),
    });
    let dynamic: Arc<dyn ModelReadThrough> = Arc::<Installs>::clone(&installs);
    let slot = &mut Arc::get_mut(state).unwrap().model_read_through;
    slot.read_through = Some(dynamic);
    Some(installs)
}

struct Gateway {
    listener: TcpListener,
    app: Router,
    provider: TcpListener,
    state: Arc<ServerState>,
}
impl Gateway {
    async fn start(
        step: Option<Arc<dyn PreCall<UserAPIKeyAuth>>>,
        key: Option<UserAPIKeyAuth>,
    ) -> Self {
        Self::with(step, key, false).await.0
    }
    // late leaves the router to the model read-through, which installs it on the first miss
    async fn with(
        step: Option<Arc<dyn PreCall<UserAPIKeyAuth>>>,
        key: Option<UserAPIKeyAuth>,
        late: bool,
    ) -> (Self, Option<Arc<Installs>>) {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = provider.local_addr().unwrap();
        let config = gateway_config(base);
        let mut state = state_for(&config);
        let reader = routed(&mut state, late);
        (Self::mounted(provider, state, step, key).await, reader)
    }
    async fn mounted(
        provider: TcpListener,
        state: Arc<ServerState>,
        step: Option<Arc<dyn PreCall<UserAPIKeyAuth>>>,
        key: Option<UserAPIKeyAuth>,
    ) -> Self {
        let app = if step.is_none() && key.is_none() {
            router(Arc::clone(&state), Router::new(), Router::new())
        } else {
            let pre_call = step.unwrap_or_else(|| pre_call_step(&state));
            let mut mounted = mount(Arc::clone(&state), pre_call);
            if let Some(restricted) = key {
                mounted = mounted.layer(Extension(restricted));
            }
            with_key_auth(mounted, &state)
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self {
            listener,
            app,
            provider,
            state,
        }
    }
    async fn connect(
        &self,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<(Client, Response), Error> {
        let address = self.listener.local_addr().unwrap();
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .unwrap();
        for &(name, value) in headers {
            request.headers_mut().insert(
                header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        let serve = async {
            let (stream, peer) = self.listener.accept().await.unwrap();
            serve_once(self.app.clone(), stream, peer).await;
        };
        let ((), response) = timeout(LIMIT, join(serve, connect_async(request)))
            .await
            .unwrap();
        response
    }
    async fn forbidden(self, path: &str, headers: &[(&str, &str)]) {
        let Error::Http(response) = self.connect(path, headers).await.unwrap_err() else {
            panic!("expected HTTP refusal")
        };
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(response.body().as_ref().is_none_or(Vec::is_empty));
        assert!(self.provider.accept().now_or_never().is_none());
    }
    async fn handshake(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        protocol: Option<&str>,
        query: &str,
    ) -> (Client, WebSocketStream<TcpStream>) {
        let (client, response) = self.connect(path, headers).await.unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut connection = response.headers().get_all(header::CONNECTION).iter();
        let token = connection.next().unwrap().as_bytes();
        assert!(token.eq_ignore_ascii_case(b"upgrade"));
        assert!(connection.next().is_none());
        assert_eq!(
            response
                .headers()
                .get(PROTOCOL)
                .map(|value| value.to_str().unwrap()),
            protocol
        );
        let (stream, _peer) = self.provider.accept().await.unwrap();
        let mut captured = None;
        let upstream = accept_hdr_async(stream, CaptureRequest(&mut captured))
            .await
            .unwrap();
        let request = captured.unwrap();
        assert_eq!(request.uri().query(), Some(query));
        assert_eq!(
            request.headers().get(header::AUTHORIZATION).unwrap(),
            "Bearer sk-provider"
        );
        (client, upstream)
    }
    async fn relay(
        self,
        path: &str,
        headers: &[(&str, &str)],
        protocol: Option<&str>,
        query: &str,
    ) {
        let (mut client, mut upstream) =
            Box::pin(self.handshake(path, headers, protocol, query)).await;
        upstream.send(Message::text(CREATED)).await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::text(CREATED)
        );
        client.send(Message::text(UPDATE)).await.unwrap();
        assert_eq!(
            upstream.next().await.unwrap().unwrap(),
            Message::text(GA_UPDATE)
        );
        let close = Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: Utf8Bytes::from("finished"),
        }));
        upstream.send(close.clone()).await.unwrap();
        assert_eq!(client.next().await.unwrap().unwrap(), close);
    }
}

#[rstest]
#[case::v1("/v1/realtime")]
#[case::bare("/realtime")]
#[case::openai("/openai/v1/realtime")]
#[tokio::test]
async fn route_aliases(#[case] path: &str) {
    let target = format!("{path}?model=realtime-a");
    let gateway = Gateway::start(None, None).await;
    timeout(
        LIMIT,
        gateway.relay(&target, &[KEY], None, "model=realtime-a"),
    )
    .await
    .unwrap();
}

#[derive(Deserialize)]
struct CreatedEvent {
    #[serde(rename = "type")]
    kind: String,
    session: LiveSession,
}

#[derive(Deserialize)]
struct LiveSession {
    id: String,
}

#[tokio::test]
async fn deferred_session_trace() {
    let gateway = Gateway::start(None, None).await;
    let (mut client, _response) = gateway
        .connect("/v1/realtime?model=live", &[KEY])
        .await
        .unwrap();
    let (stream, _peer) = timeout(LIMIT, gateway.provider.accept())
        .await
        .unwrap()
        .unwrap();
    let _backend = timeout(LIMIT, accept_async(stream)).await.unwrap().unwrap();
    let created = timeout(LIMIT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let event: CreatedEvent = serde_json::from_str(created.to_text().unwrap()).unwrap();
    assert_eq!(event.kind, "session.created");
    assert!(!Uuid::parse_str(&event.session.id).unwrap().is_nil());
}

#[tokio::test]
async fn upgrade_without_http_reuse() {
    let gateway = Gateway::start(None, None).await;
    timeout(
        LIMIT,
        gateway.relay(
            URL,
            &[KEY, ("connection", "Upgrade, close")],
            None,
            "model=realtime-a",
        ),
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_upgrade_handshake_expires() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _idle = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, peer) = listener.accept().await.unwrap();
    let started = Instant::now();
    let serving = serve_once(Router::new(), stream, peer);
    timeout(Duration::from_secs(6), serving).await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(5));
}

#[tokio::test]
async fn upgrade_driver_refuses_h2() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, peer) = listener.accept().await.unwrap();
    let serving = serve_once(Router::new(), stream, peer);
    let settings = async {
        let (sender, connection) =
            http2::handshake::<_, _, Body>(TokioExecutor::new(), TokioIo::new(client))
                .await
                .unwrap();
        // Hyper starts with a nonzero stream allowance until the server settings arrive.
        while connection.current_max_send_streams() > 0 && !sender.is_closed() {
            yield_now().await;
        }
        assert_eq!(connection.current_max_send_streams(), 0);
    };
    timeout(LIMIT, join(serving, settings)).await.unwrap();
}

#[tokio::test]
async fn realtime_connect() {
    let gateway = Gateway::start(None, None).await;
    timeout(
        LIMIT,
        gateway.relay(
            "/v1/realtime?model=realtime-a&intent=conversation&ignored=x",
            &[KEY, (PROTOCOL, " realtime, second ")],
            Some("realtime"),
            "model=realtime-a&intent=conversation",
        ),
    )
    .await
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(PROTOCOL, " ,  , ".parse().unwrap());
    assert!(Handshake(headers).protocol().is_none());
}

#[rstest]
#[case::absent("")]
#[case::conversation("intent=conversation")]
#[tokio::test]
async fn realtime_model_missing_403(#[case] raw: &str) {
    let close = Query::parse(raw).model().unwrap_err();
    assert_eq!(
        (close.code, close.reason.as_str()),
        (1008, "model query parameter is required")
    );
    Gateway::start(None, None)
        .await
        .forbidden(&format!("/realtime?{raw}"), &[KEY])
        .await;
}

#[tokio::test]
async fn realtime_model_denied_403() {
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"models":["realtime-a"]}"#).unwrap(),
    ))
    .unwrap();
    let server = state_for(&empty_config());
    let close = super::authorize(&server, &key, "realtime-b")
        .await
        .unwrap_err();
    assert_eq!(close.code, 1008);
    assert!(!close.reason.is_empty());
    assert_eq!(denied(&"x".repeat(130)).reason, "x".repeat(120));
    Gateway::start(None, Some(key))
        .await
        .forbidden("/v1/realtime?model=realtime-b", &[KEY])
        .await;
}

#[rstest]
#[case::default("intent=transcription", "gpt-realtime-whisper", None)]
#[case::explicit(
    "intent=transcription&model=realtime-a",
    "realtime-a",
    Some("realtime-a")
)]
#[case::empty("model=&intent=transcription", "", Some(""))]
fn transcription_default_model(
    #[case] raw: &str,
    #[case] expected: &str,
    #[case] explicit: Option<&str>,
) {
    let query = Query::parse(raw);
    assert_eq!(query.model().unwrap(), expected);
    let params = Templates::default().project(&query);
    assert_eq!(params.get("model").map(String::as_str), explicit);
    assert_eq!(params.get("intent").unwrap(), "transcription");
    let (parts, ()) = Request::get(format!("/realtime?{raw}"))
        .body(())
        .unwrap()
        .into_parts();
    let original = parts.uri.clone();
    let request = synthetic(parts, &RealtimeRequestBodyCache::default(), expected);
    assert_eq!(request.uri.path(), "/v1/realtime");
    assert_eq!(request.extensions.get::<OriginalUri>().unwrap().0, original);
    assert_eq!(
        &request.extensions.get::<RequestBodyInput>().unwrap().body,
        &format!(r#"{{"model": "{expected}"}}"#).into_bytes()
    );
}

#[tokio::test]
async fn explicit_transcription_reaches_the_provider() {
    let gateway = Gateway::start(None, None).await;
    timeout(
        LIMIT,
        gateway.relay(
            "/realtime?intent=transcription&model=realtime-a&guardrails=+,+&other=x",
            &[KEY],
            None,
            "model=realtime-a&intent=transcription",
        ),
    )
    .await
    .unwrap();
}

struct Block(&'static str);
#[async_trait]
impl PreCall<UserAPIKeyAuth> for Block {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.route_type, RouteType::Realtime);
        assert_eq!(input.request.method, Method::POST);
        assert_eq!(input.request.uri.path(), "/v1/realtime");
        let headers = &input.request.headers;
        assert!(headers.get(header::AUTHORIZATION).unwrap().is_sensitive());
        let offered = headers.get(PROTOCOL).unwrap();
        assert!(offered.is_sensitive());
        assert_eq!(offered, "realtime,openai-insecure-api-key.sk-test");
        assert_eq!(input.model, Some("realtime-a"));
        let original = input.request.extensions.get::<OriginalUri>().unwrap();
        assert_eq!(original.0.path(), self.0);
        assert_eq!(
            original.0.query(),
            Some("model=realtime-a&guardrails=+first,+,second+")
        );
        let body = &input
            .request
            .extensions
            .get::<RequestBodyInput>()
            .unwrap()
            .body;
        assert_eq!(body, br#"{"model": "realtime-a"}"#);
        assert!(!input.skip_guardrails);
        assert_eq!(
            input.data.get("guardrails").unwrap(),
            &JsonValue::from(vec!["first", "second"])
        );
        Err(PreCallError {
            failure: PreCallFailure::Http {
                status: 400,
                detail: JsonValue::from("blocked"),
            },
            data: input.data,
        })
    }
}
#[rstest]
#[case::v1("/v1/realtime")]
#[case::bare("/realtime")]
#[case::openai("/openai/v1/realtime")]
#[tokio::test]
async fn precall_guardrail_1011(#[case] path: &'static str) {
    let gateway = Gateway::start(Some(Arc::new(Block(path))), None).await;
    let url = format!("{path}?model=realtime-a&guardrails=+first,+,second+");
    let offers = (PROTOCOL, "realtime,openai-insecure-api-key.sk-test");
    let (mut client, response) = gateway.connect(&url, &[KEY, offers]).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        timeout(LIMIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::text(r#"{"type":"error","error":{"type":"guardrail_error","message":"blocked"}}"#)
    );
    assert_eq!(
        timeout(LIMIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: Utf8Bytes::from("Pre-call error")
        }))
    );
    assert!(gateway.provider.accept().now_or_never().is_none());
}

#[tokio::test]
async fn auth_missing() {
    Gateway::start(None, None).await.forbidden(URL, &[]).await;
}

#[rstest]
#[case::basic("Basic wrong")]
#[case::bearer("Bearer sk-wrong")]
#[tokio::test]
async fn auth_invalid(#[case] credential: &str) {
    Gateway::start(None, None)
        .await
        .forbidden(URL, &[("authorization", credential)])
        .await;
}

#[rstest]
#[case::api_key(("api-key","sk-test"), None)]
#[case::browser((PROTOCOL,"realtime,openai-insecure-api-key.sk-test"),Some("realtime"))]
#[case::first((PROTOCOL,"openai-insecure-api-key.sk-test,realtime"),Some("openai-insecure-api-key.sk-test"))]
#[tokio::test]
async fn alternate_auth(#[case] header: (&str, &str), #[case] selected: Option<&str>) {
    let gateway = Gateway::start(None, None).await;
    timeout(
        LIMIT,
        gateway.relay(URL, &[header], selected, "model=realtime-a"),
    )
    .await
    .unwrap();
}

#[rstest]
#[case::unauthorized(401, CloseCode::Policy)]
#[case::forbidden(403, CloseCode::Policy)]
#[case::limited(429, CloseCode::Again)]
#[case::unavailable(503, CloseCode::Error)]
#[tokio::test]
async fn upstream_handshake_refusal(#[case] status: u16, #[case] code: CloseCode) {
    let gateway = Gateway::start(None, None).await;
    refusal(&gateway, URL, status, code).await;
}

async fn refusal(gateway: &Gateway, path: &str, status: u16, code: CloseCode) {
    use tokio::io::AsyncWriteExt as _;
    let (mut client, response) = gateway.connect(path, &[KEY]).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let (mut stream, _peer) = timeout(LIMIT, gateway.provider.accept())
        .await
        .unwrap()
        .unwrap();
    let reply = format!("HTTP/1.1 {status} Error\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(reply.as_bytes()).await.unwrap();
    let message = format!("Upstream realtime handshake rejected with HTTP {status}");
    assert_eq!(
        timeout(LIMIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::text(format!(
            r#"{{"type":"error","error":{{"type":"server_error","message":"{message}"}}}}"#
        ))
    );
    let close = CloseFrame {
        code,
        reason: Utf8Bytes::from(message),
    };
    assert_eq!(
        timeout(LIMIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Close(Some(close))
    );
}

#[tokio::test]
async fn slot_release() {
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"models":["realtime-a"],"max_parallel_requests":1}"#).unwrap(),
    ))
    .unwrap();
    let gateway = Gateway::start(None, Some(key)).await;
    let (mut client, _response) = gateway.connect(URL, &[KEY]).await.unwrap();
    let (stream, _peer) = timeout(LIMIT, gateway.provider.accept())
        .await
        .unwrap()
        .unwrap();
    let mut upstream = timeout(LIMIT, accept_async(stream)).await.unwrap().unwrap();
    client.close(None).await.unwrap();
    assert!(matches!(
        timeout(LIMIT, upstream.next()).await.unwrap(),
        Some(Ok(Message::Close(_)))
    ));
    timeout(LIMIT, gateway.relay(URL, &[KEY], None, "model=realtime-a"))
        .await
        .unwrap();
}

#[rstest]
#[case::unlogged(Cleanup::Unlogged, Decimal::ZERO, Some(Decimal::ZERO))]
#[case::failed(Cleanup::FailureLogged, Decimal::ZERO, Some(Decimal::ZERO))]
#[case::cancelled(Cleanup::Cancelled, Decimal::ZERO, Some(Decimal::ONE))]
#[case::success(Cleanup::SuccessLogged, Decimal::ZERO, Some(Decimal::ONE))]
// Subtracting MAX from the target adjustment of -1 overflows before the counter write.
#[case::release_error(Cleanup::Unlogged, Decimal::MAX, None)]
#[tokio::test]
async fn reservation_handoff(
    #[case] cleanup: Cleanup,
    #[case] applied_adjustment: Decimal,
    #[case] remaining: Option<Decimal>,
) {
    let store = cache();
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.budget = Arc::new(services(&store, true));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let name = "spend:user:realtime";
    seed_spend(&store, name, 1.0_f64);
    let entry = ReservationEntry {
        counter_key: Some(name.to_owned()),
        entity_type: CounterEntityType::User,
        entity_id: "realtime".to_owned(),
        reserved_cost: Some(Decimal::ONE),
        applied_adjustment,
    };
    let handle = ReservationHandle::new(Decimal::ONE, vec![entry], Decimal::ZERO);
    handle.0.lock().unwrap().callback_bound = true;
    let slot = ReservationSlot::default();
    slot.set(handle.clone());
    let (mut parts, ()) = Request::new(()).into_parts();
    parts.extensions.insert(slot.clone());
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut resources = Resources::take(&state, key, &parts);
    assert!(slot.0.lock().unwrap().is_none());
    match cleanup {
        Cleanup::Unlogged => resources.reject(denied("missing")).await,
        Cleanup::FailureLogged | Cleanup::SuccessLogged | Cleanup::Cancelled => {
            resources.finish(cleanup).await;
        }
    }
    assert_eq!(counter(&store, name).await, remaining);
    let status = handle.0.lock().unwrap();
    assert_eq!(status.finalized, remaining != Some(Decimal::ONE));
    assert_eq!(status.callback_bound, remaining == Some(Decimal::ONE));
}

#[tokio::test]
async fn cancelled_upgrade() {
    let store = cache();
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.budget = Arc::new(services(&store, true));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let slot = ReservationSlot::default();
    let handle = ReservationHandle::new(Decimal::ZERO, Vec::new(), Decimal::ZERO);
    slot.set(handle.clone());
    let (mut parts, ()) = Request::new(()).into_parts();
    parts.extensions.insert(slot);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    drop(Resources::take(&state, key, &parts));
    drain_tasks(&state).await;
    assert!(handle.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn configured_credentials() {
    let lookup = BTreeMap::from([
        ("VERTEXAI_PROJECT".to_owned(), "project".to_owned()),
        ("VERTEXAI_CREDENTIALS".to_owned(), "test".to_owned()),
    ]);
    let config = ConfigLoader { lookup }.load("model_list: []").unwrap();
    let resolved = settings(&state_for(&config)).unwrap();
    assert_eq!(resolved.vertexai_project.as_deref(), Some("project"));
    assert!(resolved.vertexai_credentials.is_some());
}

#[tokio::test]
async fn live_provider_key_after_mount() {
    let gateway = Gateway::start(None, None).await;
    gateway
        .state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("OPENAI_API_KEY".to_owned(), "sk-provider".to_owned());
    timeout(
        LIMIT,
        gateway.relay("/realtime?model=live-key", &[KEY], None, "model=realtime-a"),
    )
    .await
    .unwrap();
}

// the old pick answered a model only the router knows as unknown
#[tokio::test]
async fn router_alias_reaches_its_row() {
    let gateway = Gateway::start(None, None).await;
    let relayed = gateway.relay(
        "/v1/realtime?model=realtime-alias",
        &[KEY],
        None,
        "model=realtime-a",
    );
    timeout(LIMIT, relayed).await.unwrap();
}

#[tokio::test]
async fn upstream_internal_failure() {
    let gateway = Gateway::start(None, None).await;
    let (mut client, response) = gateway
        .connect("/v1/realtime?model=api_key%3Dabcdefgh+failed", &[KEY])
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    let event = timeout(LIMIT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        event,
        Message::text(
            r#"{"type":"error","error":{"type":"server_error","message":"400: {'error': '_arealtime: Invalid model name passed in model=REDACTED failed. Call `/v1/models` to view available models for your key.'}"}}"#
        )
    );
    let close = timeout(LIMIT, client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        close,
        Message::Close(Some(CloseFrame {
            code: CloseCode::Error,
            reason: Utf8Bytes::from(
                "400: {'error': '_arealtime: Invalid model name passed in model=REDACTED failed. Call `/v1/models` to view available models "
            )
        }))
    );
    assert!(gateway.provider.accept().now_or_never().is_none());
}

// route_request's model read-through installs the first router on the miss, and the retry dials its row
#[tokio::test]
async fn read_through_serves_the_first_miss() {
    let (gateway, reader) = Gateway::with(None, None, true).await;
    assert!(gateway.state.shared.router.get().is_none());
    timeout(LIMIT, gateway.relay(URL, &[KEY], None, "model=realtime-a"))
        .await
        .unwrap();
    let asked = reader.unwrap().asked.lock().unwrap().clone();
    assert!(asked.iter().any(|model| model == "realtime-a"), "{asked:?}");
}

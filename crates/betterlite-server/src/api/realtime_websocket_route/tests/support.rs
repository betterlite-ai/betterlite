use std::collections::BTreeMap;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::Response;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::realtime_websocket_route::QueryTemplates;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    ClientFrame, ClientSocket, RouteSocket, SocketAuth, SocketError, SocketRoute, SocketServePort,
};
use bytes::Bytes;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use crate::api::realtime_websocket_route::{
    RealtimeAccess, RealtimeReleases, RealtimeRouteDeps, RealtimeSessions, SessionCall, SessionEnd,
    SessionFailure, realtime_websocket_router,
};
use crate::passthrough::websocket::WebSocketState;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

pub(super) const SESSION_CREATED: &str = r#"{"type":"session.created"}"#;
const LOGGING: &str = r#"{"model":"realtime-a","call_type":"_arealtime","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"logged-call","function_id":""}"#;

// every socket call, port call and release in the order they ran, so a test reads the whole sequence at once
pub(super) type Journal = Arc<Mutex<Vec<String>>>;

fn record(journal: &Journal, entry: String) {
    journal
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
}

// the accepted client: each call is a journal entry, and the client disconnects whenever the relay reads it
struct FakeSocket {
    journal: Journal,
}

#[async_trait]
impl ClientSocket for FakeSocket {
    async fn accept(&self) -> Result<(), SocketError> {
        record(&self.journal, "accept".to_owned());
        Ok(())
    }

    async fn receive(&self) -> Result<ClientFrame, SocketError> {
        Ok(ClientFrame::Disconnect)
    }

    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        record(&self.journal, format!("send {text}"));
        Ok(())
    }

    async fn send_bytes(&self, _bytes: Bytes) -> Result<(), SocketError> {
        record(&self.journal, "send bytes".to_owned());
        Ok(())
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        record(&self.journal, format!("close {code} {reason}"));
        Ok(())
    }

    fn headers(&self) -> HeaderMap {
        HeaderMap::new()
    }

    fn client_state(&self) -> WebSocketState {
        WebSocketState::Connected
    }
}

#[async_trait]
impl RouteSocket for FakeSocket {
    async fn accept_with_protocol(&self, subprotocol: Option<&str>) -> Result<(), SocketError> {
        record(&self.journal, format!("accept {subprotocol:?}"));
        Ok(())
    }

    fn path(&self) -> &str {
        ""
    }

    fn query(&self) -> &str {
        ""
    }
}

// the upgrade port hands the route one recording socket and the key the auth stage passed
struct FakeServe {
    journal: Journal,
}

#[async_trait]
impl SocketServePort for FakeServe {
    async fn serve(
        &self,
        _request: Request<Body>,
        auth: SocketAuth,
        route: SocketRoute,
    ) -> Response {
        let key = match auth {
            SocketAuth::Key(key) => Some(*key),
            SocketAuth::Route => None,
        };
        let socket: Arc<dyn RouteSocket> = Arc::new(FakeSocket {
            journal: Arc::clone(&self.journal),
        });
        route(socket, key).await
    }
}

struct FakeAccess {
    journal: Journal,
    denial: Option<String>,
}

#[async_trait]
impl RealtimeAccess for FakeAccess {
    async fn authorize(
        &self,
        _request: &Parts,
        _key: &UserAPIKeyAuth,
        model: &str,
    ) -> Result<(), Box<ProxyException>> {
        record(&self.journal, format!("authorize {model}"));
        match &self.denial {
            None => Ok(()),
            Some(message) => Err(Box::new(exception(message))),
        }
    }
}

// what one pre-call saw of the synthetic request and the data the route built
pub(super) struct SeenPreCall {
    pub(super) data: JsonMap,
    pub(super) method: Method,
    pub(super) uri: Uri,
    pub(super) route_type: RouteType,
    pub(super) model: Option<String>,
}

pub(super) struct FakePreCall {
    journal: Journal,
    failure: Option<PreCallFailure>,
    seen: Mutex<Vec<SeenPreCall>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        record(&self.journal, "pre_call".to_owned());
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SeenPreCall {
                data: input.data.clone(),
                method: input.request.method.clone(),
                uri: input.request.uri.clone(),
                route_type: input.route_type,
                model: input.model.map(str::to_owned),
            });
        let mut data = input.data;
        data.insert(
            "litellm_call_id".to_owned(),
            serde_json::from_str(r#""call-1""#).unwrap(),
        );
        match &self.failure {
            Some(failure) => Err(PreCallError {
                failure: failure.clone(),
                data,
            }),
            None => Ok(PreCallOutput {
                data,
                logging: logging_state(),
            }),
        }
    }
}

// what route_request saw: the route model, the explicit query projection and the pre-call's data
pub(super) struct SeenSession {
    pub(super) model: String,
    pub(super) query_params: IndexMap<String, String>,
    pub(super) data: JsonMap,
}

pub(super) struct FakeSessions {
    journal: Journal,
    end: SessionEnd,
    seen: Mutex<Vec<SeenSession>>,
}

#[async_trait]
impl RealtimeSessions for FakeSessions {
    // the mock provider's first event reaches the client through the handle the relay shares
    async fn run(&self, call: SessionCall) -> SessionEnd {
        record(&self.journal, "session".to_owned());
        call.client
            .socket
            .lock()
            .await
            .send_text(SESSION_CREATED)
            .await
            .unwrap();
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SeenSession {
                model: call.model,
                query_params: call.query_params,
                data: call.data,
            });
        self.end.clone()
    }
}

struct FakeReleases {
    journal: Journal,
}

#[async_trait]
impl RealtimeReleases for FakeReleases {
    async fn release_budget(&self, _reservation: &ReservationHandle) {
        record(&self.journal, "release budget".to_owned());
    }

    async fn release_parallel(&self, _key: &UserAPIKeyAuth, call_id: Option<&str>) {
        let named = call_id.unwrap_or("none");
        record(&self.journal, format!("release parallel {named}"));
    }
}

// the ports one test changes from the passing defaults
#[derive(Default)]
pub(super) struct Setup {
    pub(super) denial: Option<String>,
    pub(super) failure: Option<PreCallFailure>,
    pub(super) end: SessionEnd,
}

pub(super) struct Harness {
    journal: Journal,
    pre_call: Arc<FakePreCall>,
    sessions: Arc<FakeSessions>,
    pub(super) cancellation: CancellationToken,
    router: Router,
}

pub(super) fn harness(setup: Setup) -> Harness {
    let journal = Journal::default();
    let pre_call = Arc::new(FakePreCall {
        journal: Arc::clone(&journal),
        failure: setup.failure,
        seen: Mutex::new(Vec::new()),
    });
    let sessions = Arc::new(FakeSessions {
        journal: Arc::clone(&journal),
        end: setup.end,
        seen: Mutex::new(Vec::new()),
    });
    let cancellation = CancellationToken::new();
    let router = realtime_websocket_router(RealtimeRouteDeps {
        sockets: Arc::new(FakeServe {
            journal: Arc::clone(&journal),
        }),
        access: Arc::new(FakeAccess {
            journal: Arc::clone(&journal),
            denial: setup.denial,
        }),
        pre_call: Arc::<FakePreCall>::clone(&pre_call),
        sessions: Arc::<FakeSessions>::clone(&sessions),
        releases: Arc::new(FakeReleases {
            journal: Arc::clone(&journal),
        }),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        templates: QueryTemplates::default(),
        cancellation: cancellation.clone(),
    });
    Harness {
        journal,
        pre_call,
        sessions,
        cancellation,
        router,
    }
}

impl Harness {
    // one authenticated handshake carrying a budget reservation the route takes over
    pub(super) async fn handshake(&self, path: &str, headers: &[(&str, &str)]) -> StatusCode {
        let slot = ReservationSlot::<ReservationHandle>::default();
        slot.set(ReservationHandle::new(
            Decimal::ZERO,
            Vec::new(),
            Decimal::ZERO,
        ));
        let mut builder = Request::builder()
            .uri(path)
            .extension(key())
            .extension(slot);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        self.send(builder.body(Body::empty()).unwrap()).await
    }

    pub(super) async fn send(&self, request: Request<Body>) -> StatusCode {
        self.router.clone().oneshot(request).await.unwrap().status()
    }

    pub(super) fn entries(&self) -> Vec<String> {
        self.journal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn pre_calls(&self) -> Vec<SeenPreCall> {
        drained(&self.pre_call.seen)
    }

    pub(super) fn sessions(&self) -> Vec<SeenSession> {
        drained(&self.sessions.seen)
    }
}

// what the fakes saw so far, handed to the test once
fn drained<Item>(seen: &Mutex<Vec<Item>>) -> Vec<Item> {
    take(&mut *seen.lock().unwrap_or_else(PoisonError::into_inner))
}

pub(super) fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

pub(super) fn exception(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "auth_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// JSON for the tests through serde_json's parser, so no banned object path reaches the lint table
pub(super) fn object(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

pub(super) fn internal(message: &str) -> SessionFailure {
    SessionFailure::Internal {
        message: message.to_owned(),
    }
}

fn logging_state() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(LOGGING).unwrap();
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap(),
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

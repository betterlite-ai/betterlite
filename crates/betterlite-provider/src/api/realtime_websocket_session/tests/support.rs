use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::future::{Future, pending, ready};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, SourceFailure,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_bedrock::agentcore_stream::UuidV4;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::realtime_events::client::RealtimeClient;
use betterlite_bedrock::realtime_events::stream::StreamError;
use betterlite_bedrock::realtime_transport::error::ProviderClass;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::{RealtimeRuntime, RuntimeConfig};
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::realtime_backend_relay::source::{
    BackendRefusal, RealtimeFailureDispatch,
};
use betterlite_core::api::realtime_backend_transport::dial::{
    ConnectedBackend, DialRequest, RealtimeSsl, RealtimeWebSocketDialer,
};
use betterlite_core::api::realtime_backend_transport::error::{ClientCloseError, DialError};
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, RealtimeClientSocket,
};
use betterlite_core::api::realtime_connect::token::{
    VertexAccessTokenSource, VertexTokenError, VertexTokenFuture,
};
use betterlite_core::api::realtime_connect::{
    ConnectionArgs, ConnectionQuery, RealtimeConnectParams, RealtimeConnection,
};
use betterlite_core::api::realtime_contracts::config::{BaseRealtimeConfig, Environment};
use betterlite_core::api::realtime_contracts::error::{HeaderMap, WebSocketError};
use betterlite_core::api::realtime_contracts::events::{
    RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_core::api::realtime_contracts::transport::{
    RealtimeBackend, RealtimeMessage, WebSocketScope,
};
use betterlite_core::api::realtime_session_state::logging::{
    RealtimeLogging, RealtimeSuccessQueue, SessionInput, SuccessWork,
};
use betterlite_core::api::realtime_websocket_dialer::WebSocketDialer;
use betterlite_core::api::vertex_chirp::target::{
    AccessTokenError, AccessTokenFuture, AccessTokenResolver,
};
use betterlite_core::api::vertex_location::VertexLocationError;
use betterlite_core::api::vertex_realtime_factory::VertexRealtimeError;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use futures_util::{SinkExt as _, StreamExt as _};
use http::StatusCode;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};
use tokio_tungstenite::{accept_async, accept_hdr_async};
use tokio_util::sync::CancellationToken;

use crate::api::realtime_websocket_session::{
    RealtimeConfigs, RealtimeLoggingPorts, RealtimeSessionDeps, RealtimeSessionError,
    VertexConfigRequest, run_realtime_session,
};

pub(super) const TEST_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const MAX_MESSAGE_SIZE: usize = 1024 * 1024;
pub(super) const LOGGING_SESSION_ID: &str = "realtime-test-session";
pub(super) const SESSION_CREATED: &str =
    r#"{"type":"session.created","session":{"id":"sess_1","model":"gpt-4o-realtime-preview"}}"#;

// A local websocket server: frames then the client's close, or a rejected upgrade
pub(super) enum Behaviour {
    Frames(Vec<String>),
    Refuse(u16),
}

pub(super) struct Server {
    address: SocketAddr,
    tasks: tokio::sync::Mutex<JoinSet<(u16, String)>>,
}

impl Server {
    pub(super) async fn start(behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the test listener did not bind");
        let address = listener.local_addr().expect("the test listener address");
        let mut tasks = JoinSet::new();
        match behaviour {
            Behaviour::Frames(frames) => drop(tasks.spawn(serve_frames(listener, frames))),
            Behaviour::Refuse(status) => drop(tasks.spawn(serve_refusal(listener, status))),
        }
        Self {
            address,
            tasks: tokio::sync::Mutex::new(tasks),
        }
    }

    pub(super) fn ws_base(&self) -> String {
        format!("ws://{}", self.address)
    }

    pub(super) fn http_base(&self) -> String {
        format!("http://{}", self.address)
    }

    // The close the client sent after the server's frames
    pub(super) async fn finish(&self) -> (u16, String) {
        let mut tasks = self.tasks.lock().await;
        let joined = timeout(TEST_TIMEOUT, tasks.join_next())
            .await
            .expect("the server task did not end")
            .expect("the server task is missing");
        joined.expect("the server task failed")
    }
}

async fn serve_frames(listener: TcpListener, frames: Vec<String>) -> (u16, String) {
    let (stream, _peer) = listener.accept().await.expect("accept");
    let mut socket = accept_async(stream).await.expect("handshake");
    for frame in frames {
        socket
            .send(Message::Text(Utf8Bytes::from(frame)))
            .await
            .expect("frame");
    }
    let read = socket.next().await.expect("close").expect("frame");
    let Message::Close(Some(close)) = read else {
        panic!("expected a close frame");
    };
    (u16::from(close.code), close.reason.as_str().to_owned())
}

async fn serve_refusal(listener: TcpListener, status: u16) -> (u16, String) {
    let (stream, _peer) = listener.accept().await.expect("accept");
    drop(accept_hdr_async(stream, Refusal { status }).await);
    (0, String::new())
}

struct Refusal {
    status: u16,
}

impl Callback for Refusal {
    fn on_request(
        self,
        _request: &Request,
        _response: Response,
    ) -> Result<Response, ErrorResponse> {
        let mut rejected = ErrorResponse::new(Some(String::from("rejected")));
        *rejected.status_mut() =
            StatusCode::from_u16(self.status).expect("the refusal status is valid");
        Err(rejected)
    }
}

#[derive(Debug, Default)]
pub(super) struct SocketLog {
    pub(super) sent: Vec<String>,
    pub(super) closes: Vec<(u16, Option<String>)>,
}

struct RecordingSocket {
    log: Arc<Mutex<SocketLog>>,
    changed: Arc<Notify>,
}

#[async_trait]
impl RealtimeClientSocket for RecordingSocket {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sent
            .push(data.to_owned());
        self.changed.notify_one();
        Ok(())
    }

    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        pending::<Result<String, WebSocketError>>().await
    }

    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), ClientCloseError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closes
            .push((code, reason.map(str::to_owned)));
        Ok(())
    }
}

// A client socket that answers queued frames, so an adapter over the handle can be read on its own
pub(super) struct ReplySocket {
    log: Arc<Mutex<SocketLog>>,
    frames: Mutex<VecDeque<String>>,
}

impl ReplySocket {
    pub(super) fn new(log: Arc<Mutex<SocketLog>>, frames: Vec<String>) -> Self {
        Self {
            log,
            frames: Mutex::new(VecDeque::from(frames)),
        }
    }
}

#[async_trait]
impl RealtimeClientSocket for ReplySocket {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sent
            .push(data.to_owned());
        Ok(())
    }

    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        match self
            .frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
        {
            Some(frame) => Ok(frame),
            None => Err(WebSocketError {
                message: String::from("the test socket has no frames left"),
            }),
        }
    }

    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), ClientCloseError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closes
            .push((code, reason.map(str::to_owned)));
        Ok(())
    }
}

// A client socket whose close fails with one scripted error, the way a completed response rejects a close
struct RefusingCloseSocket {
    log: Arc<Mutex<SocketLog>>,
    error: ClientCloseError,
}

#[async_trait]
impl RealtimeClientSocket for RefusingCloseSocket {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sent
            .push(data.to_owned());
        Ok(())
    }

    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        pending::<Result<String, WebSocketError>>().await
    }

    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), ClientCloseError> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closes
            .push((code, reason.map(str::to_owned)));
        Err(self.error.clone())
    }
}

// The plan's connect arguments as the dialer saw them
#[derive(Debug, Clone)]
pub(super) struct DialObservation {
    pub(super) url: String,
    pub(super) headers: HeaderMap,
    pub(super) ssl: RealtimeSsl,
    pub(super) max_size: usize,
    pub(super) open_timeout: Duration,
}

pub(super) struct RecordingDialer {
    inner: WebSocketDialer,
    pub(super) observations: Mutex<Vec<DialObservation>>,
}

impl Default for RecordingDialer {
    fn default() -> Self {
        let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the proxy policy");
        Self {
            inner: WebSocketDialer {
                proxy: Arc::new(proxy),
            },
            observations: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl RealtimeWebSocketDialer for RecordingDialer {
    async fn connect(&self, request: &DialRequest<'_>) -> Result<ConnectedBackend, DialError> {
        self.observations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DialObservation {
                url: request.url.to_owned(),
                headers: request.headers.clone(),
                ssl: request.ssl.clone(),
                max_size: request.max_size,
                open_timeout: request.open_timeout,
            });
        self.inner.connect(request).await
    }
}

// A dialer that answers every attempt with one scripted error, the way a hung or refused handshake does
pub(super) struct FailingDialer {
    pub(super) error: DialError,
    pub(super) attempts: AtomicUsize,
}

#[async_trait]
impl RealtimeWebSocketDialer for FailingDialer {
    async fn connect(&self, _request: &DialRequest<'_>) -> Result<ConnectedBackend, DialError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        Err(self.error.clone())
    }
}

#[derive(Debug, Default)]
pub(super) struct LogBook {
    pub(super) pre_calls: Vec<(IndexMap<String, Json>, String)>,
}

#[derive(Clone)]
pub(super) struct RecordingLogging {
    book: Arc<Mutex<LogBook>>,
}

impl RealtimeLogging for RecordingLogging {
    fn pre_call(&self, input: &SessionInput<'_>, api_key: &str) {
        match input {
            SessionInput::Record(record) => {
                self.book
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pre_calls
                    .push(((*record).clone(), api_key.to_owned()));
            }
            SessionInput::Text(_) => {}
        }
    }

    fn record_model_call_detail(&self, _key: &str, _value: Json) {}

    fn dispatch_success_handlers(&self, _messages: &[IndexMap<String, Json>]) -> SuccessWork {
        Box::pin(async {})
    }
}

pub(super) struct RecordingQueue;

impl RealtimeSuccessQueue for RecordingQueue {
    fn enqueue(&self, _work: SuccessWork) -> bool {
        true
    }
}

pub(super) struct RecordingFailure;

impl RealtimeFailureDispatch for RecordingFailure {
    fn dispatch_failure_handlers(
        &self,
        _refusal: &BackendRefusal,
        _prefer_async_handlers: bool,
    ) -> SuccessWork {
        Box::pin(async {})
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VertexObservation {
    pub(super) model: String,
    pub(super) access_token: String,
    pub(super) project: String,
    pub(super) location: Option<String>,
}

pub(super) struct TestConfigs {
    pub(super) config: Arc<TestConfig>,
    pub(super) fail_vertex: bool,
    pub(super) vertex_requests: Mutex<Vec<VertexObservation>>,
}

impl TestConfigs {
    pub(super) fn new(url: String) -> Self {
        Self {
            config: Arc::new(TestConfig {
                url,
                seen_api_keys: Mutex::new(Vec::new()),
            }),
            fail_vertex: false,
            vertex_requests: Mutex::new(Vec::new()),
        }
    }
}

impl RealtimeConfigs for TestConfigs {
    type Config = TestConfig;

    fn provider_config(&self, _tag: RealtimeConfigTag) -> Arc<TestConfig> {
        Arc::clone(&self.config)
    }

    fn vertex_config(
        &self,
        request: VertexConfigRequest<'_>,
    ) -> Result<Arc<TestConfig>, VertexRealtimeError> {
        self.vertex_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(VertexObservation {
                model: request.model.to_owned(),
                access_token: request.access_token.expose_secret().to_owned(),
                project: request.project.to_owned(),
                location: request.location.map(str::to_owned),
            });
        if self.fail_vertex {
            return Err(VertexRealtimeError::Target(VertexLocationError::Required));
        }
        Ok(Arc::clone(&self.config))
    }
}

pub(super) struct TestConfig {
    pub(super) url: String,
    pub(super) seen_api_keys: Mutex<Vec<Option<String>>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the test provider config has no realtime transform")]
pub(super) struct TestConfigError;

impl BaseRealtimeConfig for TestConfig {
    type Error = TestConfigError;
    type Backend = TestBackend;

    fn validate_environment(
        &self,
        environment: &Environment<'_>,
    ) -> Result<HeaderMap, TestConfigError> {
        self.seen_api_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(environment.api_key.map(str::to_owned));
        Ok(HeaderMap::new())
    }

    fn get_complete_url(
        &self,
        _api_base: Option<&str>,
        _model: &str,
        _api_key: Option<&str>,
    ) -> String {
        self.url.clone()
    }

    fn transform_realtime_request(
        &self,
        _message: &str,
        _model: &str,
        _session_configuration_request: Option<&str>,
    ) -> Result<Vec<RealtimeMessage>, TestConfigError> {
        Ok(Vec::new())
    }

    fn transform_realtime_response(
        &self,
        _message: &RealtimeMessage,
        _model: &str,
        _input: &RealtimeResponseTransformInput,
    ) -> Result<RealtimeResponseTypedDict, TestConfigError> {
        Err(TestConfigError)
    }
}

pub(super) struct TestBackend;

fn no_backend() -> WebSocketError {
    WebSocketError {
        message: String::from("the test provider config has no backend"),
    }
}

#[async_trait]
impl RealtimeBackend for TestBackend {
    async fn send(&mut self, _message: RealtimeMessage) -> Result<(), WebSocketError> {
        Err(no_backend())
    }

    async fn recv(&mut self, _decode: Option<bool>) -> Result<RealtimeMessage, WebSocketError> {
        Err(no_backend())
    }

    async fn close(&mut self) -> Result<(), WebSocketError> {
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the test runtime does not connect")]
pub(super) struct TestRuntimeError;

impl ProviderClass for TestRuntimeError {
    fn provider_class_name(&self) -> Option<&str> {
        None
    }

    fn provider_message(&self) -> Option<&str> {
        None
    }
}

#[derive(Default)]
pub(super) struct TestRuntime {
    configs: Mutex<Vec<RuntimeConfig>>,
}

impl RealtimeRuntime for TestRuntime {
    type Error = TestRuntimeError;

    fn connect(
        &self,
        config: RuntimeConfig,
    ) -> impl Future<
        Output = Result<Box<dyn RealtimeClient<Error = Self::Error>>, StreamError<Self::Error>>,
    > + Send {
        self.configs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(config);
        ready(Err(StreamError {
            message: String::from("the test runtime does not connect"),
            source: None,
        }))
    }
}

impl TestRuntime {
    pub(super) fn regions(&self) -> Vec<String> {
        self.configs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|config| config.region.clone())
            .collect()
    }
}

#[derive(Default)]
pub(super) struct TestResolver {
    regions: Mutex<Vec<String>>,
}

impl RealtimeCredentials for TestResolver {
    fn resolve(
        &self,
        _settings: &AwsSettings,
        region: &str,
    ) -> impl Future<Output = Result<Option<Credentials>, CredentialError>> + Send {
        self.regions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(region.to_owned());
        ready(Ok(Some(Credentials {
            access_key_id: SecretString::from("test-access-key"),
            secret_access_key: SecretString::from("test-secret-key"),
            session_token: None,
        })))
    }
}

impl TestResolver {
    pub(super) fn regions(&self) -> Vec<String> {
        self.regions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) struct TestTokens;

impl VertexAccessTokenSource for TestTokens {
    type Error = VertexTokenError;

    fn resolve<'source>(
        &'source self,
        _credentials: Option<&'source Json>,
        _project_id: Option<&'source str>,
    ) -> VertexTokenFuture<'source> {
        Box::pin(async {
            Err(VertexTokenError {
                message: String::from("the test token source is unused"),
            })
        })
    }
}

pub(super) struct TestRefresh;

impl AccessTokenResolver for TestRefresh {
    fn resolve_access_token(&self) -> AccessTokenFuture<'_> {
        Box::pin(async { Err(AccessTokenError) })
    }
}

pub(super) struct TestSources;

fn unavailable(kind: &str) -> SourceFailure {
    SourceFailure {
        class: String::from("ValueError"),
        status: None,
        message: format!("the test has no {kind} source"),
    }
}

impl CredentialSources for TestSources {
    fn client_secret<'source>(
        &'source self,
        _record: &ClientSecretRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Err(unavailable("client secret"))
    }

    fn username_password<'source>(
        &'source self,
        _record: &UsernamePasswordRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Err(unavailable("username and password"))
    }

    fn sdk_refresh<'source>(
        &'source self,
        _scope: &str,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Err(unavailable("refresh"))
    }

    fn default_credential<'source>(
        &'source self,
        _scope: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        None
    }

    fn oidc(&self, _input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        Err(unavailable("oidc"))
    }
}

pub(super) struct Fixture {
    dialer: Arc<dyn RealtimeWebSocketDialer>,
    pub(super) configs: TestConfigs,
    client: ClientHandle,
    pub(super) socket_log: Arc<Mutex<SocketLog>>,
    pub(super) changed: Arc<Notify>,
    pub(super) book: Arc<Mutex<LogBook>>,
    redactor: Redactor,
    logging: RecordingLogging,
    pub(super) runtime: TestRuntime,
    pub(super) resolver: TestResolver,
    pub(super) cancellation: CancellationToken,
}

impl Fixture {
    pub(super) fn new(
        dialer: Arc<dyn RealtimeWebSocketDialer>,
        config_url: String,
        scope: WebSocketScope,
    ) -> Self {
        let socket_log = Arc::new(Mutex::new(SocketLog::default()));
        let changed = Arc::new(Notify::new());
        let book = Arc::new(Mutex::new(LogBook::default()));
        let socket: Box<dyn RealtimeClientSocket> = Box::new(RecordingSocket {
            log: Arc::clone(&socket_log),
            changed: Arc::clone(&changed),
        });
        Self {
            dialer,
            configs: TestConfigs::new(config_url),
            client: ClientHandle {
                socket: Arc::new(tokio::sync::Mutex::new(socket)),
                scope,
            },
            socket_log,
            changed,
            logging: RecordingLogging {
                book: Arc::clone(&book),
            },
            book,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor"),
            runtime: TestRuntime::default(),
            resolver: TestResolver::default(),
            cancellation: CancellationToken::new(),
        }
    }

    // Swaps in a socket whose close fails, so a failure handler's close guard can be read on its own
    pub(super) async fn refuse_close(&self, error: ClientCloseError) {
        let socket: Box<dyn RealtimeClientSocket> = Box::new(RefusingCloseSocket {
            log: Arc::clone(&self.socket_log),
            error,
        });
        *self.client.socket.lock().await = socket;
    }

    pub(super) fn deps(&self) -> RealtimeSessionDeps<'_, Infallible, TestRuntime, TestResolver> {
        let dialer: Arc<dyn RealtimeWebSocketDialer> = Arc::clone(&self.dialer);
        RealtimeSessionDeps {
            dialer,
            client: self.client.clone(),
            logging_session_id: LOGGING_SESSION_ID,
            logged_event_types: LoggedEventTypes::Default,
            guardrails: &[],
            callbacks: Vec::new(),
            redactor: &self.redactor,
            verification: Verification::Enabled,
            max_message_size_bytes: MAX_MESSAGE_SIZE,
            cancellation: self.cancellation.clone(),
            bedrock_runtime: &self.runtime,
            bedrock_credentials: &self.resolver,
            ids: Box::new(UuidV4),
            logging: RealtimeLoggingPorts {
                logging: Box::new(self.logging.clone()),
                worker: Some(Box::new(RecordingQueue)),
                failure: Box::new(RecordingFailure),
            },
        }
    }
}

pub(super) async fn run(
    connection: RealtimeConnection<TestConfig>,
    fixture: &Fixture,
) -> Result<(), RealtimeSessionError> {
    run_realtime_session(connection, &fixture.configs, fixture.deps()).await
}

// Drives the session until the test's signal fires, then cancels it the way the route does
pub(super) async fn run_until<Signal, Session>(fixture: &Fixture, session: Session, signal: Signal)
where
    Session: Future<Output = Result<(), RealtimeSessionError>>,
    Signal: Future<Output = ()>,
{
    let mut session = Box::pin(session);
    tokio::select! {
        outcome = &mut session => panic!("the session ended before the test signal: {outcome:?}"),
        () = signal => {}
    }
    fixture.cancellation.cancel();
    timeout(TEST_TIMEOUT, session)
        .await
        .expect("the session did not end after cancellation")
        .expect("the cancelled session failed");
}

pub(super) async fn wait_for_attempts(dialer: &RecordingDialer, expected: usize) {
    loop {
        let attempts = dialer
            .observations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        if attempts >= expected {
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
}

// every param the session branches read starts unset: the ast-grep rules refuse ..RealtimeConnectParams::default() in a literal
pub(super) fn connect_params() -> RealtimeConnectParams {
    RealtimeConnectParams {
        api_base: None,
        api_key: None,
        api_version: None,
        azure_ad_token: None,
        timeout: None,
        generic_api_base: None,
        generic_api_version: None,
        generic_realtime_protocol: None,
        headers: None,
        extra_headers: None,
        user: None,
        metadata: None,
        litellm_metadata: None,
        guardrails: None,
        user_api_key_dict: None,
        realtime_protocol: None,
        vertex_credentials: None,
        vertex_ai_credentials: None,
        vertex_project: None,
        vertex_ai_project: None,
        vertex_location: None,
        vertex_ai_location: None,
        aws_region_name: None,
        aws_access_key_id: None,
        aws_secret_access_key: None,
        aws_session_token: None,
        aws_role_name: None,
        aws_session_name: None,
        aws_profile_name: None,
        aws_web_identity_token: None,
        aws_sts_endpoint: None,
        aws_bedrock_runtime_endpoint: None,
        aws_external_id: None,
        aws_session_tags: None,
        tenant_id: None,
        client_id: None,
        client_secret: None,
        azure_username: None,
        azure_password: None,
        azure_scope: None,
    }
}

pub(super) fn args(model: &str, api_base: Option<&str>, api_key: Option<&str>) -> ConnectionArgs {
    ConnectionArgs {
        model: model.to_owned(),
        api_base: api_base.map(str::to_owned),
        api_key: api_key.map(|key| SecretString::from(key.to_owned())),
        timeout: None,
        headers: None,
        client: None,
        user_api_key_dict: None,
        litellm_metadata: None,
        query_params: ConnectionQuery::Omitted,
    }
}

pub(super) fn header<'headers>(headers: &'headers HeaderMap, name: &str) -> &'headers str {
    match headers.get(name) {
        Some(Json::Text(value)) => value.as_str(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => panic!("the {name} header is missing or is not text"),
    }
}

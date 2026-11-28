use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::pending;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::api::realtime_backend_relay::source::BackendRefusal;
use crate::api::realtime_backend_relay::source::RealtimeBackendSource;
use crate::api::realtime_backend_relay::source::RealtimeFailureDispatch;
use crate::api::realtime_backend_relay::source::RelayReceiveError;
use crate::api::realtime_backend_transport::protocol::RealtimeSessionRelay as _;
use crate::api::realtime_backend_transport::protocol::SessionRelay;
use crate::api::realtime_contracts::close::CloseFrame;
use crate::api::realtime_contracts::close::ConnectionClosed;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_contracts::config::Environment;
use crate::api::realtime_contracts::error::HeaderMap;
use crate::api::realtime_contracts::error::WebSocketError;
use crate::api::realtime_contracts::events::AudioTranscriptionUsage;
use crate::api::realtime_contracts::events::DurationUsage;
use crate::api::realtime_contracts::events::RealtimeResponseTransformInput;
use crate::api::realtime_contracts::events::RealtimeResponseTypedDict;
use crate::api::realtime_contracts::transport::ClientWebSocket;
use crate::api::realtime_contracts::transport::RealtimeBackend;
use crate::api::realtime_contracts::transport::RealtimeMessage;
use crate::api::realtime_contracts::transport::ScopedWebSocket;
use crate::api::realtime_contracts::transport::WebSocketScope;
use crate::api::realtime_session_relay::RealtimeRelay;
use crate::api::realtime_session_relay::error::RealtimeSessionRelayError;
use crate::api::realtime_session_state::ConnectionSetup;
use crate::api::realtime_session_state::RealtimeProviderConfig;
use crate::api::realtime_session_state::RealtimeStreaming;
use crate::api::realtime_session_state::logging::RealtimeLogging;
use crate::api::realtime_session_state::logging::RealtimeSuccessQueue;
use crate::api::realtime_session_state::logging::SessionInput;
use crate::api::realtime_session_state::logging::SuccessWork;

pub(super) const SESSION_CREATED: &str = r#"{"type":"session.created","session":{"id":"s1"}}"#;
const SOURCE_CAPACITY: usize = 8;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn message_types(messages: &[IndexMap<String, Json>]) -> Vec<String> {
    let mut types = Vec::new();
    for message in messages {
        if let Some(Json::Text(kind)) = message.get("type") {
            types.push(kind.clone());
        }
    }
    types
}

type Outcome = Result<RealtimeMessage, RelayReceiveError>;

// The relay's source over a channel, so a test or a reacting socket can hand it a frame at the moment the session needs one
pub(super) struct ScriptedSource {
    receiver: mpsc::Receiver<Outcome>,
}

#[async_trait]
impl RealtimeBackendSource for ScriptedSource {
    async fn recv(&mut self, _decode: Option<bool>) -> Result<RealtimeMessage, RelayReceiveError> {
        self.receiver.recv().await.unwrap_or_else(|| {
            Err(RelayReceiveError::Closed(ConnectionClosed {
                received: None,
                message: String::from("the scripted source ended"),
            }))
        })
    }
}

#[derive(Clone)]
pub(super) struct SourceSender {
    sender: mpsc::Sender<Outcome>,
}

impl SourceSender {
    pub(super) async fn text(&self, text: &str) {
        self.push(Ok(RealtimeMessage::Text(text.to_owned()))).await;
    }

    pub(super) async fn close_with(&self, code: u16, reason: &str) {
        let closed = RelayReceiveError::Closed(ConnectionClosed {
            received: Some(CloseFrame {
                code,
                reason: reason.to_owned(),
            }),
            message: reason.to_owned(),
        });
        self.push(Err(closed)).await;
    }

    async fn push(&self, outcome: Outcome) {
        self.sender
            .send(outcome)
            .await
            .expect("the scripted source receives");
    }
}

// A frame or close a socket hands the source after one of its sends, standing for what the other side had waiting
#[derive(Clone)]
pub(super) enum Push {
    Frame(String),
    Close(u16, String),
}

pub(super) struct Reactions {
    source: SourceSender,
    plan: Vec<Vec<Push>>,
}

impl Reactions {
    async fn after(&self, attempt: usize) {
        let Some(pushes) = self.plan.get(attempt) else {
            return;
        };
        for push in pushes {
            match push {
                Push::Frame(text) => self.source.text(text).await,
                Push::Close(code, reason) => self.source.close_with(*code, reason).await,
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ClientData {
    incoming: VecDeque<Result<String, WebSocketError>>,
    sent: Vec<String>,
    attempts: usize,
    failures: Vec<usize>,
    closes: Vec<(u16, Option<String>)>,
    receives: usize,
}

impl ClientData {
    pub(super) fn queue(&mut self, message: &str) {
        self.incoming.push_back(Ok(message.to_owned()));
    }

    pub(super) fn queue_failure(&mut self, message: &str) {
        self.incoming.push_back(Err(WebSocketError {
            message: message.to_owned(),
        }));
    }

    pub(super) fn fail_send(&mut self, index: usize) {
        self.failures.push(index);
    }
}

#[derive(Clone, Default)]
pub(super) struct ClientLog(Arc<Mutex<ClientData>>);

impl ClientLog {
    pub(super) fn data(&self) -> MutexGuard<'_, ClientData> {
        lock(&self.0)
    }

    pub(super) fn sent(&self) -> Vec<String> {
        self.data().sent.clone()
    }

    pub(super) fn closes(&self) -> Vec<(u16, Option<String>)> {
        self.data().closes.clone()
    }

    pub(super) fn receives(&self) -> usize {
        self.data().receives
    }

    pub(super) fn incoming(&self) -> usize {
        self.data().incoming.len()
    }
}

struct ScriptedClient {
    log: ClientLog,
    scope: WebSocketScope,
    reactions: Reactions,
}

impl ScopedWebSocket for ScriptedClient {
    fn scope(&self) -> &WebSocketScope {
        &self.scope
    }
}

#[async_trait]
impl ClientWebSocket for ScriptedClient {
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        let attempt = {
            let mut guard = self.log.data();
            let attempt = guard.attempts;
            guard.attempts = attempt.saturating_add(1);
            attempt
        };
        if self.log.data().failures.contains(&attempt) {
            return Err(WebSocketError {
                message: format!("the scripted client send {attempt} failed"),
            });
        }
        self.log.data().sent.push(data.to_owned());
        self.reactions.after(attempt).await;
        Ok(())
    }

    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        let next = {
            let mut data = self.log.data();
            data.receives = data.receives.saturating_add(1);
            data.incoming.pop_front()
        };
        match next {
            Some(outcome) => outcome,
            None => pending().await,
        }
    }

    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), WebSocketError> {
        self.log
            .data()
            .closes
            .push((code, reason.map(str::to_owned)));
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct BackendData {
    sent: Vec<String>,
    attempts: usize,
    failures: Vec<usize>,
}

impl BackendData {
    pub(super) fn fail_send(&mut self, index: usize) {
        self.failures.push(index);
    }
}

#[derive(Clone, Default)]
pub(super) struct BackendLog(Arc<Mutex<BackendData>>);

impl BackendLog {
    pub(super) fn data(&self) -> MutexGuard<'_, BackendData> {
        lock(&self.0)
    }

    pub(super) fn sent(&self) -> Vec<String> {
        self.data().sent.clone()
    }
}

// The backend socket: a failing send still hands the source what was already queued upstream before the socket went away
pub(super) struct ScriptedBackend {
    log: BackendLog,
    reactions: Reactions,
}

#[async_trait]
impl RealtimeBackend for ScriptedBackend {
    async fn send(&mut self, message: RealtimeMessage) -> Result<(), WebSocketError> {
        let attempt = {
            let mut data = self.log.data();
            let attempt = data.attempts;
            data.attempts = attempt.saturating_add(1);
            attempt
        };
        let failed = self.log.data().failures.contains(&attempt);
        self.reactions.after(attempt).await;
        if failed {
            return Err(WebSocketError {
                message: format!("the scripted backend send {attempt} failed"),
            });
        }
        let text = match message {
            RealtimeMessage::Text(text) => text,
            RealtimeMessage::Binary(bytes) => format!("binary:{}", bytes.len()),
        };
        self.log.data().sent.push(text);
        Ok(())
    }

    async fn recv(&mut self, _decode: Option<bool>) -> Result<RealtimeMessage, WebSocketError> {
        Err(WebSocketError {
            message: String::from("the scripted backend does not read"),
        })
    }

    async fn close(&mut self) -> Result<(), WebSocketError> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScriptedProviderConfig {
    pub(super) unbilled_seconds: Option<u64>,
}

impl RealtimeProviderConfig for ScriptedProviderConfig {
    fn requires_session_configuration(&self) -> bool {
        false
    }

    fn unbilled_usage_on_close(&self, _model: &str) -> Option<AudioTranscriptionUsage> {
        self.unbilled_seconds.map(|seconds| {
            AudioTranscriptionUsage::Duration(DurationUsage {
                seconds: serde_json::Number::from(seconds),
            })
        })
    }
}

// The relay with no provider config only fixes the generic; the raw path never reads it
pub(super) struct NoProvider;

impl BaseRealtimeConfig for NoProvider {
    type Error = Infallible;
    type Backend = ScriptedBackend;

    fn validate_environment(
        &self,
        _environment: &Environment<'_>,
    ) -> Result<HeaderMap, Infallible> {
        Ok(HeaderMap::new())
    }

    fn transform_realtime_request(
        &self,
        _message: &str,
        _model: &str,
        _session_configuration_request: Option<&str>,
    ) -> Result<Vec<RealtimeMessage>, Infallible> {
        Ok(Vec::new())
    }

    fn transform_realtime_response(
        &self,
        _message: &RealtimeMessage,
        _model: &str,
        _input: &RealtimeResponseTransformInput,
    ) -> Result<RealtimeResponseTypedDict, Infallible> {
        Ok(RealtimeResponseTypedDict {
            response: Json::Null,
            current_output_item_id: None,
            current_response_id: None,
            current_delta_chunks: None,
            current_conversation_id: None,
            current_item_chunks: None,
            current_delta_type: None,
            session_configuration_request: None,
        })
    }
}

pub(super) struct NoDispatch;

impl RealtimeFailureDispatch for NoDispatch {
    fn dispatch_failure_handlers(
        &self,
        _refusal: &BackendRefusal,
        _prefer_async_handlers: bool,
    ) -> SuccessWork {
        Box::pin(async {})
    }
}

#[derive(Clone, Default)]
pub(super) struct RecordingLogging {
    dispatches: Arc<Mutex<usize>>,
    details: Arc<Mutex<Vec<String>>>,
}

impl RecordingLogging {
    pub(super) fn dispatch_count(&self) -> usize {
        *lock(&self.dispatches)
    }

    pub(super) fn detail_keys(&self) -> Vec<String> {
        lock(&self.details).clone()
    }
}

impl RealtimeLogging for RecordingLogging {
    fn pre_call(&self, _input: &SessionInput<'_>, _api_key: &str) {}

    fn record_model_call_detail(&self, key: &str, _value: Json) {
        lock(&self.details).push(key.to_owned());
    }

    fn dispatch_success_handlers(&self, _messages: &[IndexMap<String, Json>]) -> SuccessWork {
        {
            let mut count = lock(&self.dispatches);
            *count = count.saturating_add(1);
        };
        Box::pin(async {})
    }
}

impl RealtimeSuccessQueue for RecordingLogging {
    fn enqueue(&self, _work: SuccessWork) -> bool {
        true
    }
}

pub(super) struct Fixture {
    pub(super) client: ClientLog,
    pub(super) backend: BackendLog,
    pub(super) logging: RecordingLogging,
    pub(super) log_success: bool,
    pub(super) provider: Option<ScriptedProviderConfig>,
    pub(super) client_reactions: Vec<Vec<Push>>,
    pub(super) backend_reactions: Vec<Vec<Push>>,
    pub(super) sender: SourceSender,
}

pub(super) fn harness() -> (Fixture, ScriptedSource) {
    let (sender, receiver) = mpsc::channel(SOURCE_CAPACITY);
    let fixture = Fixture {
        client: ClientLog::default(),
        backend: BackendLog::default(),
        logging: RecordingLogging::default(),
        log_success: false,
        provider: None,
        client_reactions: Vec::new(),
        backend_reactions: Vec::new(),
        sender: SourceSender { sender },
    };
    (fixture, ScriptedSource { receiver })
}

pub(super) type RelayResult = Result<(), RealtimeSessionRelayError<Infallible, Infallible>>;

pub(super) async fn run(
    fixture: Fixture,
    scripted_source: Option<ScriptedSource>,
    token: &CancellationToken,
) -> (RelayResult, RealtimeStreaming) {
    let dispatch = NoDispatch;
    let mut relay = RealtimeRelay::<NoProvider, Infallible> {
        provider: None,
        guardrails: &[],
        callbacks: Vec::new(),
        redactor: None,
        failure_dispatch: &dispatch,
    };
    let mut state = streaming(fixture);
    let source =
        scripted_source.map(|scripted| -> Box<dyn RealtimeBackendSource> { Box::new(scripted) });
    let result = relay
        .relay(SessionRelay {
            state: &mut state,
            source,
            cancellation: token,
        })
        .await;
    (result, state)
}

fn scripted_client(log: ClientLog, plan: Vec<Vec<Push>>, source: SourceSender) -> ScriptedClient {
    ScriptedClient {
        log,
        scope: WebSocketScope::default(),
        reactions: Reactions { source, plan },
    }
}

fn scripted_backend(
    log: BackendLog,
    plan: Vec<Vec<Push>>,
    source: SourceSender,
) -> ScriptedBackend {
    ScriptedBackend {
        log,
        reactions: Reactions { source, plan },
    }
}

// The state both sockets and the fixture's logging answer through, ready for one session
fn streaming(fixture: Fixture) -> RealtimeStreaming {
    let Fixture {
        client,
        backend,
        logging,
        log_success,
        provider,
        client_reactions,
        backend_reactions,
        sender,
    } = fixture;
    let client_socket = scripted_client(client, client_reactions, sender.clone());
    let backend_socket = scripted_backend(backend, backend_reactions, sender);
    let logger = log_success.then(|| -> Box<dyn RealtimeLogging> { Box::new(logging.clone()) });
    let worker =
        log_success.then(|| -> Box<dyn RealtimeSuccessQueue> { Box::new(logging.clone()) });
    let provider_config =
        provider.map(|config| -> Box<dyn RealtimeProviderConfig> { Box::new(config) });
    RealtimeStreaming::new(ConnectionSetup {
        client: Some(Box::new(client_socket)),
        backend: Some(Box::new(backend_socket)),
        logging: logger,
        logging_worker: worker,
        provider_config,
        event_normalizer: None,
        logged_real_time_event_types: LoggedEventTypes::All,
        model: String::from("scripted"),
        user_api_key_dict: None,
        request_data: Some(IndexMap::new()),
        force_transcription_model: None,
        client_wants_beta: false,
        backend_uses_beta_protocol: None,
    })
}

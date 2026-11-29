use std::convert::Infallible;
use std::sync::Arc;

use betterlite_bedrock::agentcore_stream::UuidV4;
use betterlite_core::api::realtime_backend_transport::error::DialError;
use betterlite_core::api::realtime_backend_transport::protocol::ClientHandle;
use betterlite_core::api::realtime_connect::RealtimeConnectCall;
use betterlite_core::api::realtime_connect::RealtimeConnectError;
use betterlite_core::api::realtime_connect::dispatch::arealtime as connect_realtime;
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_guardrails::callback::RealtimeGuardrail;
use betterlite_core::api::realtime_session_logging::PreCallSettings;
use betterlite_core::api::realtime_session_logging::RealtimeLoggingObject;
use betterlite_core::api::realtime_session_logging::RealtimeLoggingParts;
use betterlite_core::api::realtime_session_logging::queue::RealtimeLogQueue;
use betterlite_foundry::chat::sources::NoSources;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_provider::api::realtime_websocket_session::RealtimeLoggingPorts;
use betterlite_provider::api::realtime_websocket_session::RealtimeSessionDeps;
use betterlite_provider::api::realtime_websocket_session::dispatch::ProviderRealtimeDispatch;
use betterlite_provider::api::realtime_websocket_session::error::RealtimeSessionError;
use betterlite_provider::api::realtime_websocket_session::run_realtime_session;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, future_into_py_with_locals, get_current_locals};
use tokio::sync::Mutex;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use super::convert;
use super::convert::ConvertError;
use super::convert::arealtime::ConnectArguments;
use super::error::CallFailure;
use super::http;
use super::http::Prepared;
use super::session::RealtimeSession;
use super::socket::PythonClientSocket;

type Blobs = Vec<Vec<u8>>;
type Pending = PyResult<Py<PyAny>>;

#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRealtimeSession {
    session: Arc<RealtimeSession>,
}

#[pymethods]
impl NativeRealtimeSession {
    #[new]
    fn new(settings: &str) -> PyResult<Self> {
        let session = RealtimeSession::build(settings)
            .map_err(|error| CallFailure::class("ValueError", error.to_string()).exception())?;
        Ok(Self {
            session: Arc::new(session),
        })
    }

    // acreate_realtime_client_secret: the provider's JSON body as text, or the class LiteLLM raises
    fn aclient_secret(&self, py: Python<'_>, payload: &str, _blobs: Blobs) -> Pending {
        let envelope: convert::Payload =
            serde_json::from_str(payload).map_err(ConvertError::Json)?;
        let arguments = convert::client_secret(envelope.arguments);
        answer(py, &self.session, Prepared::ClientSecret(arguments))
    }

    // acreate_realtime_transcription_session: the provider's JSON body as text
    fn atranscription_session(&self, py: Python<'_>, payload: &str, _blobs: Blobs) -> Pending {
        let envelope: convert::Payload =
            serde_json::from_str(payload).map_err(ConvertError::Json)?;
        let arguments = convert::transcription(envelope.arguments);
        answer(py, &self.session, Prepared::Transcription(arguments))
    }

    // arealtime_calls: the SDP answer as text, with the offer arriving as the last blob
    fn acalls(&self, py: Python<'_>, payload: &str, blobs: Blobs) -> Pending {
        let envelope: convert::Payload =
            serde_json::from_str(payload).map_err(ConvertError::Json)?;
        let arguments = convert::calls(envelope.arguments, blobs)?;
        answer(py, &self.session, Prepared::Calls(arguments))
    }

    // _arealtime: one session over the client's three websocket methods, ended by the awaited future's cancellation guard
    #[cfg_attr(test, mutants::skip)]
    fn arealtime(
        &self,
        py: Python<'_>,
        payload: &str,
        receive_text: Py<PyAny>,
        send_text: Py<PyAny>,
        close: Py<PyAny>,
        scope_headers: Vec<(String, String)>,
    ) -> Pending {
        let locals = get_current_locals(py)?;
        let envelope: convert::Payload =
            serde_json::from_str(payload).map_err(ConvertError::Json)?;
        let scope = WebSocketScope {
            headers: scope_headers,
        };
        let arguments = convert::arealtime::connect(envelope.arguments, &scope)?;
        let socket = PythonClientSocket::new(locals.clone(), receive_text, send_text, close);
        let session = Arc::clone(&self.session);
        let future = drive(session, arguments, socket, scope);
        future_into_py_with_locals(py, locals, future).map(Bound::unbind)
    }
}

// Runs the session on the runtime, so a cancelled Python future drops only the guard and the token ends the relay through its cancelled path
#[cfg_attr(test, mutants::skip)]
async fn drive(
    session: Arc<RealtimeSession>,
    arguments: ConnectArguments,
    socket: PythonClientSocket,
    scope: WebSocketScope,
) -> PyResult<()> {
    let cancellation = CancellationToken::new();
    let _guard = cancellation.clone().drop_guard();
    let tasks = session.tasks.clone();
    let handle = ClientHandle {
        socket: Arc::new(Mutex::new(Box::new(socket))),
        scope,
    };
    let outcome = match tasks
        .spawn(run_session(
            Arc::clone(&session),
            arguments,
            handle,
            cancellation,
        ))
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => Err(join_failure(&error)),
    };
    outcome
}

// B1011's connect, then B10213's relay with the logging object the session records through
#[cfg_attr(test, mutants::skip)]
async fn run_session(
    session: Arc<RealtimeSession>,
    arguments: ConnectArguments,
    handle: ClientHandle,
    cancellation: CancellationToken,
) -> PyResult<()> {
    let resolution = session.resolution();
    let logged = session
        .logging("_arealtime")
        .map_err(|error| CallFailure::class("ValueError", error.to_string()).exception())?;
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::clone(&session.configs),
        tokens: Arc::clone(&session.tokens),
        sources: NoSources,
        environment: session.environment.clone(),
        refresh_enabled: session.refresh_enabled,
    };
    let call = RealtimeConnectCall {
        model: &arguments.model,
        params: &arguments.params,
        query_params: arguments.query_params.as_ref(),
        client: None,
        client_sent_beta: arguments.client_sent_beta,
        litellm_params: &arguments.litellm_params,
    };
    let mut logging = logged.state;
    let connection = connect_realtime(
        &dispatch,
        &session.connection,
        &mut logging,
        &resolution,
        &call,
    )
    .await
    .map_err(|error| connect_failure(&error).exception())?;
    let logging_session_id = logging.litellm_trace_id.clone();
    let object = RealtimeLoggingObject::new(RealtimeLoggingParts {
        lifecycle: Arc::clone(&session.lifecycle),
        registry: Arc::clone(&session.callbacks),
        redactor: Arc::clone(&session.redactor),
        pre_call: PreCallSettings::default(),
        state: logging,
        correlation: logged.correlation,
    });
    let ports = RealtimeLoggingPorts {
        logging: Box::new(object.clone()),
        worker: Some(Box::new(RealtimeLogQueue {
            worker: Arc::clone(&session.worker),
        })),
        failure: Box::new(object),
    };
    let guardrails: &[&dyn RealtimeGuardrail<Error = Infallible>] = &[];
    let deps = RealtimeSessionDeps {
        dialer: Arc::clone(&session.dialer),
        client: handle,
        logging_session_id: &logging_session_id,
        logged_event_types: session.logged_event_types.clone(),
        guardrails,
        callbacks: Vec::new(),
        redactor: session.redactor.as_ref(),
        verification: session.verification.clone(),
        max_message_size_bytes: session.max_message_size_bytes,
        cancellation,
        bedrock_runtime: &session.bedrock_runtime,
        bedrock_credentials: &session.bedrock_credentials,
        ids: Box::new(UuidV4),
        logging: ports,
    };
    run_realtime_session(connection, session.configs.as_ref(), deps)
        .await
        .map_err(|error| session_failure(&error).exception())
}

// The provider's answer as text, or the class LiteLLM raises for its failure
fn answer(py: Python<'_>, session: &Arc<RealtimeSession>, prepared: Prepared) -> Pending {
    let owned = Arc::clone(session);
    let future = async move {
        match http::exchange(&owned, &prepared).await {
            Ok(response) => body_text(response),
            Err(error) => Err(convert::http_failure(&error).exception()),
        }
    };
    future_into_py(py, future).map(Bound::unbind)
}

fn body_text(response: UpstreamResponse) -> PyResult<String> {
    String::from_utf8(response.body).map_err(|_error| {
        CallFailure::class(
            "ValueError",
            String::from("the realtime response body is not UTF-8"),
        )
        .exception()
    })
}

// get_llm_provider's failure is BadRequestError, and the final else is LiteLLM's own ValueError
#[cfg_attr(test, mutants::skip)]
fn connect_failure(error: &RealtimeConnectError<VertexTokenError>) -> CallFailure {
    match error {
        RealtimeConnectError::Resolution(source) => CallFailure {
            kind: String::from("BadRequestError"),
            message: source.to_string(),
            status_code: Some(400),
            headers: None,
        },
        RealtimeConnectError::UnsupportedModel { .. }
        | RealtimeConnectError::VertexTokenTimeout { .. }
        | RealtimeConnectError::Token(_)
        | RealtimeConnectError::Dispatch(_)
        | RealtimeConnectError::NotBuilt(_)
        | RealtimeConnectError::Logging { .. } => {
            CallFailure::class("ValueError", error.to_string())
        }
    }
}

// A failed dial is a connection error unless the attempt timed out, and the session's own steps keep their class
#[cfg_attr(test, mutants::skip)]
fn session_failure(error: &RealtimeSessionError) -> CallFailure {
    match error {
        RealtimeSessionError::Dial(DialError::Timeout { .. }) => {
            CallFailure::class("Timeout", error.to_string())
        }
        RealtimeSessionError::Dial(_) | RealtimeSessionError::Client(_) => {
            CallFailure::class("APIConnectionError", error.to_string())
        }
        RealtimeSessionError::OpenAi(_)
        | RealtimeSessionError::Azure(_)
        | RealtimeSessionError::Vertex(_)
        | RealtimeSessionError::Contract(_)
        | RealtimeSessionError::Close(_)
        | RealtimeSessionError::UnexpectedClose { .. }
        | RealtimeSessionError::State(_)
        | RealtimeSessionError::Session(_)
        | RealtimeSessionError::SessionTags(_) => {
            CallFailure::class("ValueError", error.to_string())
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn join_failure(error: &JoinError) -> PyErr {
    CallFailure::class("APIError", error.to_string()).exception()
}

mod tests;

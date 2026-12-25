use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_bedrock::agentcore_stream::UuidV4;
use betterlite_core::api::realtime_backend_relay::relay::FAILURE_LOGGED_KEY;
use betterlite_core::api::realtime_backend_transport::error::DialError;
use betterlite_core::api::realtime_backend_transport::protocol::{ClientHandle, client_wants_beta};
use betterlite_core::api::realtime_connect::declared::{DeclaredError, declared_params};
use betterlite_core::api::realtime_connect::dispatch::arealtime as connect_realtime;
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_core::api::realtime_connect::{
    RealtimeConnectCall, RealtimeConnectError, RealtimeConnectParams, RealtimeConnection,
};
use betterlite_core::api::realtime_guardrails::callback::RealtimeGuardrail;
use betterlite_core::api::realtime_http_calls::logging::params as logged_params;
use betterlite_core::api::realtime_session_logging::queue::{RealtimeLogJob, RealtimeLogQueue};
use betterlite_core::api::realtime_session_logging::{
    PreCallSettings, RealtimeLoggingObject, RealtimeLoggingParts,
};
use betterlite_core::api::realtime_session_state::logging::SUCCESS_LOGGED_KEY;
use betterlite_core::api::realtime_websocket_route::session_end::SessionLogged;
use betterlite_foundry::chat::sources::NoSources;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::realtime_provider_configs::ProviderRealtimeConfigs;
use betterlite_provider::api::realtime_websocket_session::dispatch::ProviderRealtimeDispatch;
use betterlite_provider::api::realtime_websocket_session::error::RealtimeSessionError;
use betterlite_provider::api::realtime_websocket_session::{
    RealtimeConfigs, RealtimeLoggingPorts, RealtimeSessionDeps, run_realtime_session,
};
use indexmap::IndexMap;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::runtime::SessionRuntime;
use crate::api::realtime_routes::{RealtimeCallsRouting as _, RoutedCalls};
use crate::api::realtime_websocket_route::{
    RealtimeSessions, SessionCall, SessionEnd, SessionFailure,
};
use crate::routes::realtime::production::Routing;
use crate::state::ServerState;

// B10214's configs name their provider config only through the trait
type Connection = RealtimeConnection<<ProviderRealtimeConfigs as RealtimeConfigs>::Config>;

#[derive(Debug, Error)]
enum ParamsError {
    #[error("the realtime call data is not JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error(transparent)]
    Declared(DeclaredError),
}

// route_request over the router, B1011's connect and B10213's relay, on the server's shared session runtime
pub(super) struct ServerSessions {
    pub(super) state: Arc<ServerState>,
    pub(super) routing: Routing,
    pub(super) runtime: SessionRuntime,
}

#[async_trait]
impl RealtimeSessions for ServerSessions {
    // the oracle cases reach this server wiring; the route tests swap in their own sessions
    #[cfg_attr(test, mutants::skip)]
    async fn run(&self, call: SessionCall) -> SessionEnd {
        let routed = match self.routing.route(&call.model).await {
            Ok(routed) => routed,
            Err(failure) => return internal(failure.message),
        };
        let litellm_model = routed.litellm_model.clone();
        let params = match connect_params(&call.data, routed) {
            Ok(params) => params,
            Err(error) => return internal(error.to_string()),
        };
        let api_base = params.api_base.clone().map_or(Json::Null, Json::Text);
        let litellm_params = logged_params([("api_base", api_base)]);
        let connect = RealtimeConnectCall {
            model: &litellm_model,
            params: &params,
            query_params: Some(&call.query_params),
            client: None,
            client_sent_beta: client_wants_beta(&call.client.scope),
            litellm_params: &litellm_params,
        };
        let mut logging = call.logging;
        match Box::pin(self.connect(&connect, &mut logging)).await {
            Ok(connection) => {
                Box::pin(self.relay(connection, logging, call.client, call.cancellation)).await
            }
            Err(error) => internal(error.to_string()),
        }
    }
}

impl ServerSessions {
    // B1011's arealtime over B10214's configs and tokens and the proxy environment, with no Azure sources of the route's own
    async fn connect(
        &self,
        call: &RealtimeConnectCall<'_>,
        logging: &mut LoggingState,
    ) -> Result<Connection, RealtimeConnectError<VertexTokenError>> {
        let runtime = &self.runtime;
        let dispatch = ProviderRealtimeDispatch {
            configs: Arc::clone(&runtime.configs),
            tokens: Arc::clone(&runtime.tokens),
            sources: NoSources,
            environment: self.state.shared.environment.clone(),
            refresh_enabled: runtime.refresh_enabled,
        };
        let resolution = runtime.transport.resolution();
        connect_realtime(&dispatch, &runtime.connection, logging, &resolution, call).await
    }

    // the session logs on the pre-call's own logging object, so finally reads the keys the relay recorded there
    async fn relay(
        &self,
        connection: Connection,
        logging: LoggingState,
        client: ClientHandle,
        cancellation: CancellationToken,
    ) -> SessionEnd {
        let runtime = &self.runtime;
        let worker = match LoggingWorker::<RealtimeLogJob>::start(WorkerSettings::default()) {
            Ok(worker) => Arc::new(worker),
            Err(error) => return internal(error.to_string()),
        };
        let logging_session_id = logging.litellm_trace_id.clone();
        let object = self.logging_object(logging);
        let guardrails: &[&dyn RealtimeGuardrail<Error = Infallible>] = &[];
        let deps = RealtimeSessionDeps {
            dialer: Arc::clone(&runtime.dialer),
            client,
            logging_session_id: &logging_session_id,
            logged_event_types: runtime.logged_event_types.clone(),
            guardrails,
            callbacks: Vec::new(),
            redactor: runtime.redactor.as_ref(),
            verification: runtime.verification.clone(),
            max_message_size_bytes: runtime.max_message_size_bytes,
            cancellation,
            bedrock_runtime: &runtime.bedrock_runtime,
            bedrock_credentials: &self.state.shared.aws_credentials,
            ids: Box::new(UuidV4),
            logging: RealtimeLoggingPorts {
                logging: Box::new(object.clone()),
                worker: Some(Box::new(RealtimeLogQueue {
                    worker: Arc::clone(&worker),
                })),
                failure: Box::new(object.clone()),
            },
        };
        let relayed = Box::pin(run_realtime_session(
            connection,
            runtime.configs.as_ref(),
            deps,
        ))
        .await;
        self.ended(&object, worker, relayed)
    }

    // B10215's object over the server's registry and the state the pre-call and the connect wrote
    fn logging_object(&self, logging: LoggingState) -> RealtimeLoggingObject {
        RealtimeLoggingObject::new(RealtimeLoggingParts {
            lifecycle: Arc::clone(&self.runtime.lifecycle),
            registry: Arc::clone(&self.state.shared.callbacks),
            redactor: Arc::clone(&self.runtime.redactor),
            pre_call: PreCallSettings::default(),
            input_callbacks: Vec::new(),
            state: logging,
            correlation: CorrelationContext::default(),
        })
    }

    // finally reads both keys right after the relay, before the queued work may have run
    fn ended(
        &self,
        object: &RealtimeLoggingObject,
        worker: Arc<LoggingWorker<RealtimeLogJob>>,
        relayed: Result<(), RealtimeSessionError>,
    ) -> SessionEnd {
        let logged = SessionLogged {
            success: matches!(object.detail(SUCCESS_LOGGED_KEY), Some(Json::Bool(true))),
            failure: matches!(object.detail(FAILURE_LOGGED_KEY), Some(Json::Bool(true))),
        };
        // the queued success and failure work outlives the socket, so the worker drains on the server's tracker
        let _draining = self.state.shared.http.tracker.spawn(async move {
            let _report = worker.stop().await;
        });
        SessionEnd {
            logged,
            failure: relayed.err().map(|error| session_failure(&error)),
        }
    }
}

// the kwargs route_request hands _arealtime: the pre-call data's declared keys, then the picked deployment's credentials
fn connect_params(
    data: &JsonMap,
    routed: RoutedCalls,
) -> Result<RealtimeConnectParams, ParamsError> {
    let document = serde_json::to_value(data).map_err(ParamsError::Json)?;
    let mut kwargs =
        serde_json::from_value::<IndexMap<String, Json>>(document).map_err(ParamsError::Json)?;
    let mut params = declared_params(&mut kwargs, RealtimeConnectParams::default())
        .map_err(ParamsError::Declared)?;
    params.api_base = routed.api_base;
    params.api_key = routed.api_key;
    params.api_version = routed.api_version;
    params.timeout = Some(routed.timeout_seconds);
    Ok(params)
}

// InvalidStatus reaches the endpoint's own except branch; every other failure is its str(e)
fn session_failure(error: &RealtimeSessionError) -> SessionFailure {
    match error {
        RealtimeSessionError::Dial(DialError::InvalidStatus { status_code, .. }) => {
            SessionFailure::HandshakeRefused {
                status_code: *status_code,
            }
        }
        RealtimeSessionError::Dial(_)
        | RealtimeSessionError::OpenAi(_)
        | RealtimeSessionError::Azure(_)
        | RealtimeSessionError::Vertex(_)
        | RealtimeSessionError::Contract(_)
        | RealtimeSessionError::Client(_)
        | RealtimeSessionError::Close(_)
        | RealtimeSessionError::UnexpectedClose { .. }
        | RealtimeSessionError::State(_)
        | RealtimeSessionError::Session(_)
        | RealtimeSessionError::SessionTags(_) => SessionFailure::Internal {
            message: error.to_string(),
        },
    }
}

// a failure before the relay started: nothing was logged, so finally releases both resources
fn internal(message: String) -> SessionEnd {
    SessionEnd {
        logged: SessionLogged::default(),
        failure: Some(SessionFailure::Internal { message }),
    }
}

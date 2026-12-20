use std::error::Error as StdError;
use std::time::Duration;

use betterlite_azure::realtime::connect::RealtimeConnectSettings as AzureSettings;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::RealtimeRuntime;
use betterlite_config::tls::Verification;
use betterlite_core::api::realtime_backend_relay::source::RealtimeBackendSource;
use betterlite_core::api::realtime_backend_transport::dial::{
    ConnectedBackend, DialRequest, RealtimeWebSocketDialer, SizeLimitedSource,
};
use betterlite_core::api::realtime_backend_transport::error::DialError;
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, ClientSlot, RealtimeSessionRelay as _, SessionRelay, client_wants_beta,
};
use betterlite_core::api::realtime_connect::{ConnectionArgs, ConnectionQuery};
use betterlite_core::api::realtime_contracts::close::close_after_handshake_refusal;
use betterlite_core::api::realtime_contracts::transport::RealtimeBackend;
use betterlite_core::api::realtime_session_relay::RealtimeRelay;
use betterlite_core::api::realtime_session_state::logging::RealtimeLogging;
use betterlite_openai::realtime::connect::RealtimeConnectSettings;
use betterlite_openai::realtime::url::QueryParams;
use betterlite_redact::secret::Redactor;
use secrecy::{ExposeSecret, SecretString};

use super::RealtimeSessionDeps;
use super::direct_state::{DirectParts, close_backend, settle_relay};
use super::error::RealtimeSessionError;
use super::failure;
use super::noprovider::NoProvider;
use super::plan::{self, FailureShape, PreviewLogger, SessionPlan};

// websockets' default open_timeout; the direct handlers connect once and never retry
const DIRECT_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

// The two direct handlers that differ only in their plan builder: OpenAIRealtime and XAIRealtime
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DirectKind {
    OpenAi,
    Xai,
}

// The direct handlers' sources: the two B2457 kinds and Azure, whose handler has its own plan and no preview
pub(super) enum DirectBranch {
    Kind(DirectKind),
    Azure {
        api_version: String,
        protocol: String,
        azure_ad_token: Option<SecretString>,
    },
}

// LiteLLM's try around connect, bidirectional_forward and the context-manager exit: a plan error stays outside it
pub(super) async fn run<CallbackError, Runtime, Resolver>(
    branch: DirectBranch,
    args: ConnectionArgs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let ports = PlanPorts {
        client: &deps.client,
        logging: deps.logging.logging.as_ref(),
        redactor: deps.redactor,
        verification: &deps.verification,
        max_message_size_bytes: deps.max_message_size_bytes,
    };
    let plan = branch_plan(branch, &args, &ports)?;
    let shape = plan.shape;
    let client = deps.client.clone();
    let redactor = deps.redactor;
    let outcome = relay_session(plan, args, deps).await;
    settle(outcome, shape, &client, redactor).await
}

// The deps values a direct plan reads, kept out of the generic session so the plan builders need no type parameters
struct PlanPorts<'deps> {
    client: &'deps ClientHandle,
    logging: &'deps dyn RealtimeLogging,
    redactor: &'deps Redactor,
    verification: &'deps Verification,
    max_message_size_bytes: usize,
}

// The Azure branch builds its own plan from the branch and the connection args; the two kinds ask the shared direct plan
fn branch_plan(
    branch: DirectBranch,
    args: &ConnectionArgs,
    ports: &PlanPorts<'_>,
) -> Result<SessionPlan, RealtimeSessionError> {
    match branch {
        DirectBranch::Kind(kind) => direct_plan(kind, args, ports),
        DirectBranch::Azure {
            api_version,
            protocol,
            azure_ad_token,
        } => {
            let settings = AzureSettings {
                api_base: args.api_base.as_deref(),
                api_key: args.api_key.as_ref(),
                azure_ad_token: azure_ad_token.as_ref(),
                model: &args.model,
                api_version: Some(api_version.as_str()),
                realtime_protocol: Some(protocol.as_str()),
                query_params: connector_query(&args.query_params),
                ssl_verification: ports.verification,
                max_message_size_bytes: ports.max_message_size_bytes,
            };
            plan::connection_plan(plan::ConnectionSource::Azure(&settings))
        }
    }
}

// The preview logs before either handler connects, so a plan error is the only failure with no client close
fn direct_plan(
    kind: DirectKind,
    args: &ConnectionArgs,
    ports: &PlanPorts<'_>,
) -> Result<SessionPlan, RealtimeSessionError> {
    let settings = RealtimeConnectSettings {
        api_base: args.api_base.as_deref(),
        api_key: args.api_key.as_ref(),
        model: &args.model,
        query_params: connector_query(&args.query_params),
        beta_realtime: client_wants_beta(&ports.client.scope),
        ssl_verification: ports.verification,
        max_message_size_bytes: ports.max_message_size_bytes,
    };
    let api_key = args
        .api_key
        .as_ref()
        .map_or("", ExposeSecret::expose_secret);
    let mut logger = PreviewLogger {
        logging: ports.logging,
        redactor: ports.redactor,
        api_key,
    };
    match kind {
        DirectKind::OpenAi => plan::connection_plan(plan::ConnectionSource::OpenAi {
            settings: &settings,
            logger: &mut logger,
        }),
        DirectKind::Xai => plan::connection_plan(plan::ConnectionSource::Xai {
            settings: &settings,
            logger: &mut logger,
        }),
    }
}

// The dial and the relay; a dial error still reaches settle, and the context-manager close runs after the relay
async fn relay_session<CallbackError, Runtime, Resolver>(
    plan: SessionPlan,
    args: ConnectionArgs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    match open_backend(&plan, deps.dialer.as_ref()).await {
        Ok((sender, source)) => {
            let parts = DirectParts {
                plan,
                args,
                client: deps.client,
                sender,
                logging: deps.logging,
                logged_event_types: deps.logged_event_types,
            };
            let (mut state, failure) = parts.into_state();
            let mut relay = RealtimeRelay::<NoProvider, CallbackError> {
                provider: None,
                guardrails: deps.guardrails,
                callbacks: deps.callbacks,
                redactor: Some(deps.redactor),
                failure_dispatch: failure.as_ref(),
            };
            let relayed = relay
                .relay(SessionRelay {
                    state: &mut state,
                    source,
                    cancellation: &deps.cancellation,
                })
                .await;
            settle_relay(relayed, close_backend(&mut state).await)
        }
        Err(error) => Err(error),
    }
}

// _close_after_upstream_handshake_refusal answers the status, and any other error takes the plan's failure shape
async fn settle(
    outcome: Result<(), RealtimeSessionError>,
    shape: FailureShape,
    client: &ClientHandle,
    redactor: &Redactor,
) -> Result<(), RealtimeSessionError> {
    match outcome {
        Ok(()) => Ok(()),
        Err(RealtimeSessionError::Dial(DialError::InvalidStatus { status_code, .. })) => {
            let mut slot = ClientSlot {
                handle: client.clone(),
            };
            close_after_handshake_refusal(&mut slot, status_code)
                .await
                .map_err(RealtimeSessionError::Contract)
        }
        Err(error) => failure::handle(shape, &error, client, redactor).await,
    }
}

// One connect with the plan's arguments; the receiving half stays bounded by the plan's message cap
async fn open_backend(
    plan: &SessionPlan,
    dialer: &dyn RealtimeWebSocketDialer,
) -> Result<
    (
        Box<dyn RealtimeBackend>,
        Option<Box<dyn RealtimeBackendSource>>,
    ),
    RealtimeSessionError,
> {
    let headers = plan.dial_headers();
    let ConnectedBackend { sender, source } = dialer
        .connect(&DialRequest {
            url: &plan.url,
            headers: &headers,
            ssl: &plan.ssl,
            max_size: plan.max_message_size_bytes,
            open_timeout: DIRECT_OPEN_TIMEOUT,
        })
        .await?;
    let max_message_size_bytes = plan.max_message_size_bytes;
    let bounded_source = source.map(|inner| -> Box<dyn RealtimeBackendSource> {
        Box::new(SizeLimitedSource {
            inner,
            max_message_size_bytes,
        })
    });
    Ok((sender, bounded_source))
}

// The Connector query B1011 hands the OpenAI, xAI and Azure handlers
pub(super) const fn connector_query(params: &ConnectionQuery) -> Option<&QueryParams> {
    match params {
        ConnectionQuery::Connector(Some(query)) => Some(query),
        ConnectionQuery::Connector(None)
        | ConnectionQuery::Transport(_)
        | ConnectionQuery::Omitted => None,
    }
}

use std::error::Error as StdError;
use std::time::Duration;

use betterlite_azure::realtime::connect::RealtimeConnectSettings as AzureSettings;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::RealtimeRuntime;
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

// LiteLLM's try around connect, bidirectional_forward and the context-manager exit: a plan error stays outside it
pub(super) async fn run<CallbackError, Runtime, Resolver>(
    kind: DirectKind,
    args: ConnectionArgs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let client = deps.client.clone();
    let redactor = deps.redactor;
    let plan = direct_plan(kind, &args, &deps)?;
    let shape = plan.shape;
    settle(attempt(plan, args, deps).await, shape, &client, redactor).await
}

// The preview logs before either handler connects, so a plan error is the only failure with no client close
fn direct_plan<CallbackError, Runtime, Resolver>(
    kind: DirectKind,
    args: &ConnectionArgs,
    deps: &RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<SessionPlan, RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let settings = RealtimeConnectSettings {
        api_base: args.api_base.as_deref(),
        api_key: args.api_key.as_ref(),
        model: &args.model,
        query_params: connector_query(&args.query_params),
        beta_realtime: client_wants_beta(&deps.client.scope),
        ssl_verification: &deps.verification,
        max_message_size_bytes: deps.max_message_size_bytes,
    };
    let api_key = args
        .api_key
        .as_ref()
        .map_or("", ExposeSecret::expose_secret);
    let mut logger = PreviewLogger {
        logging: deps.logging.logging.as_ref(),
        redactor: deps.redactor,
        api_key,
    };
    match kind {
        DirectKind::OpenAi => plan::openai_plan(&settings, &mut logger),
        DirectKind::Xai => plan::xai_plan(&settings, &mut logger),
    }
}

// The Azure handler: its own plan, no preview, the same direct session and the swallow-everything failure shape
pub(super) async fn run_azure<CallbackError, Runtime, Resolver>(
    args: ConnectionArgs,
    api_version: &str,
    protocol: &str,
    azure_ad_token: Option<SecretString>,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let client = deps.client.clone();
    let redactor = deps.redactor;
    let plan = plan::azure_plan(&AzureSettings {
        api_base: args.api_base.as_deref(),
        api_key: args.api_key.as_ref(),
        azure_ad_token: azure_ad_token.as_ref(),
        model: &args.model,
        api_version: Some(api_version),
        realtime_protocol: Some(protocol),
        query_params: connector_query(&args.query_params),
        ssl_verification: &deps.verification,
        max_message_size_bytes: deps.max_message_size_bytes,
    })?;
    let shape = plan.shape;
    settle(attempt(plan, args, deps).await, shape, &client, redactor).await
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

// One connect with the plan's arguments, then the relay, then the backend close the async context manager runs on every path
async fn attempt<CallbackError, Runtime, Resolver>(
    plan: SessionPlan,
    args: ConnectionArgs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let (sender, source) = open_backend(&plan, deps.dialer.as_ref()).await?;
    let RealtimeSessionDeps {
        client,
        guardrails,
        callbacks,
        redactor,
        cancellation,
        logged_event_types,
        logging,
        ..
    } = deps;
    let parts = DirectParts {
        plan,
        args,
        client,
        sender,
        logging,
        logged_event_types,
    };
    let (mut state, failure) = parts.into_state();
    let mut relay = RealtimeRelay::<NoProvider, CallbackError> {
        provider: None,
        guardrails,
        callbacks,
        redactor: Some(redactor),
        failure_dispatch: failure.as_ref(),
    };
    let relayed = relay
        .relay(SessionRelay {
            state: &mut state,
            source,
            cancellation: &cancellation,
        })
        .await;
    settle_relay(relayed, close_backend(&mut state).await)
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
    let source = source.map(|inner| -> Box<dyn RealtimeBackendSource> {
        Box::new(SizeLimitedSource {
            inner,
            max_message_size_bytes,
        })
    });
    Ok((sender, source))
}

// The Connector query B1011 hands the OpenAI, xAI and Azure handlers
pub(super) fn connector_query(params: &ConnectionQuery) -> Option<&QueryParams> {
    match params {
        ConnectionQuery::Connector(query) => query.as_ref(),
        ConnectionQuery::Transport(_) | ConnectionQuery::Omitted => None,
    }
}

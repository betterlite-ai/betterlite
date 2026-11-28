mod bedrock;
mod direct;
mod direct_state;
mod dispatch;
mod error;
mod failure;
mod noprovider;
mod plan;
mod session;

mod tests;

use std::error::Error as StdError;
use std::sync::Arc;

use betterlite_bedrock::agentcore_stream::IdSource;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::RealtimeRuntime;
use betterlite_config::api::realtime_session_state::LoggedEventTypes;
use betterlite_config::tls::Verification;
use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::realtime_backend_relay::source::RealtimeFailureDispatch;
use betterlite_core::api::realtime_backend_transport::dial::RealtimeWebSocketDialer;
use betterlite_core::api::realtime_backend_transport::protocol::ClientHandle;
use betterlite_core::api::realtime_connect::{Branch, ConnectionArgs, RealtimeConnection};
use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig;
use betterlite_core::api::realtime_guardrail_policy::RealtimeGuardrailCallback;
use betterlite_core::api::realtime_guardrails::callback::RealtimeGuardrail;
use betterlite_core::api::realtime_session_state::logging::{
    RealtimeLogging, RealtimeSuccessQueue,
};
use betterlite_core::api::vertex_chirp::target::AccessTokenResolver;
use betterlite_core::api::vertex_realtime_factory::VertexRealtimeError;
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;
use tokio_util::sync::CancellationToken;

use self::direct::{DirectBranch, DirectKind};
pub use self::dispatch::ProviderRealtimeDispatch;
pub use self::error::RealtimeSessionError;

// The configs B10214 builds: one per provider tag, and the Vertex config its token, project and location select
pub trait RealtimeConfigs: Send + Sync {
    type Config: BaseRealtimeConfig + 'static;

    fn provider_config(&self, tag: RealtimeConfigTag) -> Arc<Self::Config>;

    fn vertex_config(
        &self,
        request: VertexConfigRequest<'_>,
    ) -> Result<Arc<Self::Config>, VertexRealtimeError>;
}

// vertex_realtime_config's arguments, which decide between the Chirp and Live configs
pub struct VertexConfigRequest<'request> {
    pub model: &'request str,
    pub access_token: &'request SecretString,
    pub resolve_access_token: &'request Arc<dyn AccessTokenResolver>,
    pub project: &'request str,
    pub location: Option<&'request str>,
}

// B10215's three logging values: the session's logging object, its success queue and the failure dispatch a refused backend reaches
pub struct RealtimeLoggingPorts {
    pub logging: Box<dyn RealtimeLogging>,
    pub worker: Option<Box<dyn RealtimeSuccessQueue>>,
    pub failure: Box<dyn RealtimeFailureDispatch>,
}

// Everything _arealtime passes its provider call and B2457's async_realtime reads, except the connection itself
pub struct RealtimeSessionDeps<'deps, CallbackError, Runtime, Resolver>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    pub dialer: Arc<dyn RealtimeWebSocketDialer>,
    pub client: ClientHandle,
    pub logging_session_id: &'deps str,
    pub logged_event_types: LoggedEventTypes,
    pub guardrails: &'deps [&'deps dyn RealtimeGuardrail<Error = CallbackError>],
    pub callbacks: Vec<&'deps dyn RealtimeGuardrailCallback<Error = CallbackError>>,
    pub redactor: &'deps Redactor,
    pub verification: Verification,
    pub max_message_size_bytes: usize,
    pub cancellation: CancellationToken,
    pub bedrock_runtime: &'deps Runtime,
    pub bedrock_credentials: &'deps Resolver,
    pub ids: Box<dyn IdSource>,
    pub logging: RealtimeLoggingPorts,
}

// _arealtime: the branch B1011 resolved decides which provider call runs, and every branch answers before the next step
pub async fn run_realtime_session<Configs, CallbackError, Runtime, Resolver>(
    connection: RealtimeConnection<Configs::Config>,
    configs: &Configs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    Configs: RealtimeConfigs,
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let RealtimeConnection { args, branch } = connection;
    run_branch(branch, args, configs, deps).await
}

// The six branches: the two generic B2457 paths, the three direct handlers and Bedrock's bridge
async fn run_branch<Configs, CallbackError, Runtime, Resolver>(
    branch: Branch<Configs::Config>,
    args: ConnectionArgs,
    configs: &Configs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    Configs: RealtimeConfigs,
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    match branch {
        Branch::ProviderConfig {
            config: provider, ..
        } => session::run(provider, args, deps).await,
        Branch::Vertex {
            access_token,
            refresh,
            project,
            location,
        } => {
            let vertex = session::VertexBranch {
                access_token,
                refresh,
                project,
                location,
            };
            session::vertex(configs, args, &vertex, deps).await
        }
        Branch::OpenAi => direct::run(DirectBranch::Kind(DirectKind::OpenAi), args, deps).await,
        Branch::Xai => direct::run(DirectBranch::Kind(DirectKind::Xai), args, deps).await,
        Branch::Azure {
            api_version,
            protocol,
            azure_ad_token,
        } => {
            let azure = DirectBranch::Azure {
                api_version,
                protocol,
                azure_ad_token,
            };
            direct::run(azure, args, deps).await
        }
        Branch::Bedrock(mut params) => bedrock::run(&args, &mut params, &deps).await,
    }
}

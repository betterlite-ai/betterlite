use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::assistants::transport::AssistantsTransport;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::thread_runs::stream::RunStreamTransport;

use crate::api::assistant_dispatch::AssistantDispatcher;
use crate::api::assistant_dispatch::outcome::AssistantOutcome;
use crate::api::assistant_dispatch::request::AssistantRequest;
use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::state::ServerState;

use super::error::CallFailure;
use super::ports::{
    PassThroughHooks, PrepareFailure, ThreadCall, ThreadCalls, ThreadHooks, ThreadOutcome,
    ThreadPrepare, ThreadReply,
};

pub(crate) struct ThreadRouteState {
    pub(crate) calls: Arc<dyn ThreadCalls>,
    pub(crate) hooks: Arc<dyn ThreadHooks>,
    pub(crate) prepare: Arc<dyn ThreadPrepare>,
    pub(crate) limits: ApiLimits,
    pub(crate) timing: DetailedTiming,
    pub(crate) router_configured: bool,
}

impl ThreadRouteState {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn production(state: &Arc<ServerState>) -> Self {
        Self {
            calls: Arc::new(ProductionCalls::from_state(state)),
            hooks: Arc::new(PassThroughHooks),
            prepare: Arc::new(LivePrepare),
            limits: ApiLimits::default(),
            timing: state.config.sections.detailed_timing,
            router_configured: !state.executor.deployments.is_empty(),
        }
    }
}

// B1103's preparation on the authenticated edge; a route test without the auth stage decorates nothing.
pub(crate) struct LivePrepare;

impl ThreadPrepare for LivePrepare {
    #[cfg_attr(test, mutants::skip)]
    fn decorate(
        &self,
        caller: &IntakeCaller,
        body: &[u8],
    ) -> Result<BTreeMap<String, Json>, PrepareFailure> {
        let (Some(server), Some(_auth)) = (caller.server.as_deref(), caller.auth.as_ref()) else {
            return Ok(BTreeMap::new());
        };
        let original: ChatRequest =
            serde_json::from_str(r#"{"messages":[]}"#).map_err(|error| PrepareFailure {
                status: 500,
                error_type: String::from("internal_server_error"),
                param: None,
                message: error.to_string(),
            })?;
        let outcome =
            request_setup::prepare(server, caller, &original, body).map_err(|failure| {
                PrepareFailure {
                    status: failure.status.as_u16(),
                    error_type: failure.error_type.to_owned(),
                    param: failure.param.clone(),
                    message: failure.message.clone(),
                }
            })?;
        Ok(outcome.result.data.into_iter().collect())
    }
}

// The production call path: B2489's dispatcher over the server's shared HTTP client.
pub(crate) struct ProductionCalls<T> {
    state: Arc<ServerState>,
    transport: Arc<T>,
}

impl ProductionCalls<ProxiedClient> {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn from_state(state: &Arc<ServerState>) -> Self {
        Self {
            state: Arc::clone(state),
            transport: Arc::new(state.shared.client.clone()),
        }
    }
}

#[cfg(test)]
impl<T> ProductionCalls<T> {
    pub(crate) fn with_transport(state: Arc<ServerState>, transport: Arc<T>) -> Self {
        Self { state, transport }
    }
}

#[async_trait]
impl<T> ThreadCalls for ProductionCalls<T>
where
    T: AssistantsTransport + RunStreamTransport + Send + Sync + 'static,
{
    #[cfg_attr(test, mutants::skip)]
    async fn call(&self, call: ThreadCall) -> Result<ThreadReply, CallFailure> {
        let state = self.state.as_ref();
        let known_models: BTreeSet<String> = BTreeSet::new();
        let custom_providers: BTreeSet<String> = BTreeSet::new();
        let resolution = ResolutionContext {
            catalog: state.shared.bundled_catalog.as_ref(),
            known_model_names: &known_models,
            custom_providers: &custom_providers,
            environment: &state.shared.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let dispatcher = AssistantDispatcher {
            settings: &state.config.sections.assistant_settings,
            resources: &state.config.sections.resource_sdk_settings,
            azure: &state.config.sections.azure_endpoints,
            environment: &state.shared.environment,
            sources: NoSources,
            resolution: &resolution,
            redactor: &state.executor.redactor,
            transport: Arc::clone(&self.transport),
            limits: ApiLimits::default(),
        };
        let request = AssistantRequest {
            operation: call.operation,
            data: &call.data,
            thread_id: call.thread_id.as_deref(),
            assistant_id: None,
            client: None,
            event_handler: None,
        };
        let outcome = dispatcher
            .dispatch(&request)
            .await
            .map_err(|error| CallFailure::from(&error))?;
        reply(outcome)
    }
}

// The four handled wrappers answer with a thread, a message or a message page; any other record is a bug here.
#[cfg_attr(test, mutants::skip)]
fn reply<S>(outcome: AssistantOutcome<S>) -> Result<ThreadReply, CallFailure> {
    match outcome {
        AssistantOutcome::Thread(thread) => Ok(ThreadReply {
            outcome: ThreadOutcome::Thread(thread),
            hidden: JsonMap::new(),
        }),
        AssistantOutcome::Message(message) => Ok(ThreadReply {
            outcome: ThreadOutcome::Message(message),
            hidden: JsonMap::new(),
        }),
        AssistantOutcome::Messages(page) => Ok(ThreadReply {
            outcome: ThreadOutcome::Messages(page),
            hidden: JsonMap::new(),
        }),
        AssistantOutcome::Assistant(_)
        | AssistantOutcome::Assistants(_)
        | AssistantOutcome::Deleted(_)
        | AssistantOutcome::Run(_) => Err(CallFailure::plain(String::from(
            "the installed assistant call returned a record the thread routes do not serve",
        ))),
    }
}

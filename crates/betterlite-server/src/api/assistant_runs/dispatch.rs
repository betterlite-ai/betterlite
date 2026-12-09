use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::assistant_run_sdk::service::RunOutcome;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::thread_runs::records::RunReply;
use betterlite_openai::thread_runs::stream::RunStream;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::api::assistant_dispatch::AssistantDispatcher;
use crate::api::assistant_dispatch::error::AssistantDispatchError;
use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::assistant_dispatch::outcome::AssistantOutcome;
use crate::api::assistant_dispatch::request::AssistantRequest;
use crate::state::ServerState;

use super::hooks::{RunEventSource, RunStreamFailure};

// The proxy's one call into B2489's dispatcher; a route test replaces it through this seam.
#[async_trait]
pub(crate) trait RunDispatch: Send + Sync {
    async fn dispatch(
        &self,
        thread_id: &str,
        data: &BTreeMap<String, Json>,
    ) -> Result<RunDispatched, AssistantDispatchError>;
}

pub(crate) enum RunDispatched {
    Polled(Option<RunReply>),
    Streaming(RunEntry),
}

// The run manager, entered when the generator is first polled: the SDK opens the provider stream there.
pub(crate) struct RunEntry {
    enter: Pin<Box<dyn Future<Output = Result<RunEventSource, RunStreamFailure>> + Send>>,
}

impl RunEntry {
    fn provider(stream: RunStream<ProxiedClient>) -> Self {
        let enter = Box::pin(async move {
            let events = stream.events().await.map_err(RunStreamFailure::Provider)?;
            let mapped: BoxStream<'static, Result<_, RunStreamFailure>> = events
                .map(|item| item.map_err(RunStreamFailure::Provider))
                .boxed();
            Ok(mapped)
        });
        Self { enter }
    }

    pub(crate) fn preopened(events: RunEventSource) -> Self {
        Self {
            enter: Box::pin(async move { Ok(events) }),
        }
    }

    pub(crate) fn failing(failure: RunStreamFailure) -> Self {
        Self {
            enter: Box::pin(async move { Err(failure) }),
        }
    }

    pub(crate) async fn enter(self) -> Result<RunEventSource, RunStreamFailure> {
        self.enter.await
    }
}

pub(crate) struct ProductionDispatch {
    server: Arc<ServerState>,
}

impl ProductionDispatch {
    pub(crate) fn new(server: Arc<ServerState>) -> Self {
        Self { server }
    }

    fn resolution<'a>(
        &'a self,
        known_model_names: &'a BTreeSet<String>,
        custom_providers: &'a BTreeSet<String>,
    ) -> ResolutionContext<'a> {
        ResolutionContext {
            catalog: self.server.shared.bundled_catalog.as_ref(),
            known_model_names,
            custom_providers,
            environment: &self.server.shared.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::from(&self.server.config),
        }
    }

    async fn dispatch_outcome(
        &self,
        thread_id: &str,
        data: &BTreeMap<String, Json>,
    ) -> Result<AssistantOutcome<RunStream<ProxiedClient>>, AssistantDispatchError> {
        let known_model_names = BTreeSet::new();
        let custom_providers = BTreeSet::new();
        let resolution = self.resolution(&known_model_names, &custom_providers);
        let dispatcher = AssistantDispatcher {
            settings: &self.server.config.sections.assistant_settings,
            resources: &self.server.config.sections.resource_sdk_settings,
            azure: &self.server.config.sections.azure_endpoints,
            environment: &self.server.shared.environment,
            sources: NoSources,
            resolution: &resolution,
            redactor: &self.server.executor.redactor,
            transport: Arc::new(self.server.shared.client.clone()),
            limits: ApiLimits::default(),
        };
        let request = AssistantRequest {
            operation: AssistantOperation::RunThread,
            data,
            thread_id: Some(thread_id),
            assistant_id: None,
            client: None,
            event_handler: None,
        };
        dispatcher.dispatch(&request).await
    }
}

#[async_trait]
impl RunDispatch for ProductionDispatch {
    async fn dispatch(
        &self,
        thread_id: &str,
        data: &BTreeMap<String, Json>,
    ) -> Result<RunDispatched, AssistantDispatchError> {
        match self.dispatch_outcome(thread_id, data).await? {
            AssistantOutcome::Run(RunOutcome::Polled(reply)) => Ok(RunDispatched::Polled(*reply)),
            AssistantOutcome::Run(RunOutcome::Streaming(stream)) => {
                Ok(RunDispatched::Streaming(RunEntry::provider(stream)))
            }
            AssistantOutcome::Assistant(_)
            | AssistantOutcome::Assistants(_)
            | AssistantOutcome::Deleted(_)
            | AssistantOutcome::Thread(_)
            | AssistantOutcome::Message(_)
            | AssistantOutcome::Messages(_) => Err(AssistantDispatchError::Exception {
                message: String::from(
                    "the assistant dispatcher returned another operation's outcome",
                ),
            }),
        }
    }
}

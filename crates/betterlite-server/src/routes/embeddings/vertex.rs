use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::owned_parameter_names::{INTERNAL_KWARG_PREFIX, owned_names};
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_openai::chat::deployment::Provider as DeploymentProvider;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::embedding_mocks_resolve;
use super::provider_route::embed as provider_embed;
use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::chat_setup::provider_call::embedding::provider_embedding_with;

// the existing embedding implementation, reached through the dispatch pipeline's port
struct EmbeddingCalls {
    executor: Arc<ChatExecutor>,
    azure: Arc<Composition>,
    regional: Option<Arc<RegionalRuntime>>,
    self_hosted: Option<Arc<SelfHostedRuntime>>,
    subscription: Option<Arc<SubscriptionRuntime>>,
    legacy: Option<Arc<LegacyProviders>>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
}

#[async_trait]
impl EmbeddingCall for EmbeddingCalls {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        let mocked = embedding_mocks_resolve(&self.executor, &call.deployment, call.request)
            .map_err(EmbeddingFailure::Route)?;
        if let Some(installed) = self.vertex_call(&call, mocked) {
            return installed.embed(call).await;
        }
        let answered = if mocked {
            provider_embed(
                &self.executor,
                &call.deployment,
                call.request,
                &self.azure,
                self.regional.as_ref(),
            )
            .await
        } else {
            provider_embedding_with(
                &self.executor,
                &call.deployment,
                call.request,
                Runtimes {
                    anthropic: None,
                    regional: self.regional.as_ref(),
                    self_hosted: self.self_hosted.as_ref(),
                    subscription: self.subscription.as_ref(),
                    azure: &self.azure,
                    logging: None,
                    legacy: self.legacy.as_ref(),
                    system_messages_first: false,
                },
            )
            .await
        };
        let (response, upstream_headers, upstream_time) =
            answered.map_err(super::embedding_port_failure)?;
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time,
        })
    }
}

impl EmbeddingCalls {
    // a vertex_ai deployment reaches the installed Vertex call unless a configured mock answers first, as on every other provider
    fn vertex_call<'source>(
        &'source self,
        call: &EmbeddingCallInput<'_>,
        mocked: bool,
    ) -> Option<&'source Arc<dyn EmbeddingCall>> {
        let vertex_wire = matches!(
            &call.deployment.provider,
            DeploymentProvider::Unsupported { model } if model.starts_with("vertex_ai/")
        );
        if mocked || !vertex_wire {
            return None;
        }
        self.vertex.as_ref()
    }
}

pub(crate) fn calls(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    runtimes: Runtimes<'_>,
) -> Arc<dyn EmbeddingCall> {
    Arc::new(EmbeddingCalls {
        executor,
        azure: Arc::clone(runtimes.azure),
        regional: runtimes.regional.cloned(),
        self_hosted: runtimes.self_hosted.cloned(),
        subscription: runtimes.subscription.cloned(),
        legacy: runtimes.legacy.cloned(),
        vertex,
    })
}

struct SemanticExecutor {
    calls: Arc<dyn EmbeddingCall>,
    deployments: Arc<dyn DeploymentPick>,
    redactor: Redactor,
}

pub(crate) fn semantic_executor(
    gateway: Arc<dyn EmbeddingCall>,
    deployments: Arc<dyn DeploymentPick>,
    redactor: Redactor,
) -> Arc<dyn GenericCallExecutor> {
    Arc::new(SemanticExecutor {
        calls: gateway,
        deployments,
        redactor,
    })
}

#[async_trait]
impl GenericCallExecutor for SemanticExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let deployment = self
            .deployments
            .pick(&request.args)
            .map_err(|error| GenericError::from(error.class))?;
        let body = embedding_request(request.args)?;
        let result = self
            .calls
            .embed(EmbeddingCallInput {
                deployment,
                request: &body,
            })
            .await
            .map_err(|error| embedding_failure(error, &self.redactor))?;
        let reply = serde_json::to_value(result.response)
            .and_then(serde_json::from_value)
            .map_err(|_error| GenericError::from(plain_error("invalid gateway embedding reply")))?;
        Ok(GenericOutcome::Json(reply))
    }
}

fn embedding_request(mut args: RequestMap) -> Result<EmbeddingRequest, GenericError> {
    let owned = owned_names();
    args.retain(|name, _| {
        let key = name.as_str();
        matches!(
            key,
            "metadata"
                | "litellm_metadata"
                | "headers"
                | "extra_headers"
                | "allowed_openai_params"
                | "mock_response"
        ) || (!key.starts_with(INTERNAL_KWARG_PREFIX) && !owned.contains(name) && key != "timeout")
    });
    let body = serde_json::to_vec(&args)
        .map_err(|_error| GenericError::from(plain_error("invalid gateway embedding request")))?;
    EmbeddingRequest::parse(&body)
        .map_err(|_error| GenericError::from(plain_error("invalid gateway embedding request")))
}

fn embedding_failure(error: EmbeddingFailure, redactor: &Redactor) -> GenericError {
    let route = error.route(redactor);
    let facts = extract_facts(&[], Some(route.failure.status));
    let message = redactor.redact_internal_details(&route.message);
    GenericError::from(
        status_error_class(&facts, &message, "", None, None)
            .unwrap_or_else(|| plain_error(&message)),
    )
}

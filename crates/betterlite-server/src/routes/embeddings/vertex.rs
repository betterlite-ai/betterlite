use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_openai::chat::client_mock;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_provider::azure_dispatch::Azure;
use betterlite_provider::azure_dispatch::call::{
    Composition, Credentials, EmbeddingCall as AzureCall, Request,
};
use betterlite_provider::azure_dispatch::compose::{prepare, prepared_request};
use betterlite_provider::operation::{OperationError, OperationResult};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;

use super::embedding_port_failure;
use super::provider_route::embed as provider_embed;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::embedding::{
    embedding_error, provider_embedding_with,
};
use crate::server::chat_setup::provider_call::{CallError, Runtimes};

// the existing embedding implementation, reached through the dispatch pipeline's port
pub(crate) struct EmbeddingCalls {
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
        self.answer(call, None).await
    }
}

impl EmbeddingCalls {
    async fn answer(
        &self,
        call: EmbeddingCallInput<'_>,
        azure: Option<&Credentials>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        let mocked = embedding_mocks_resolve(&self.executor, &call.deployment, call.request)?;
        if !mocked {
            if let Some(credentials) = azure {
                return azure_embedding(&self.executor, &self.azure, call, credentials)
                    .await
                    .map_err(embedding_port_failure);
            }
            if let Some(installed) = self.vertex_call(&call) {
                return installed.embed(call).await;
            }
        }
        self.provider_answer(call, mocked).await
    }

    async fn provider_answer(
        &self,
        call: EmbeddingCallInput<'_>,
        mocked: bool,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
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
            answered.map_err(embedding_port_failure)?;
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time,
        })
    }
    pub(crate) fn bind(self: &Arc<Self>, azure: Option<Credentials>) -> Arc<dyn EmbeddingCall> {
        match azure {
            Some(credentials) => Arc::new(AzureAttempt {
                gateway: Arc::clone(self),
                credentials,
            }),
            None => Arc::<Self>::clone(self),
        }
    }

    fn vertex_call<'source>(
        &'source self,
        call: &EmbeddingCallInput<'_>,
    ) -> Option<&'source Arc<dyn EmbeddingCall>> {
        let vertex_wire = matches!(
            &call.deployment.provider,
            DeploymentProvider::Unsupported { model } if model.starts_with("vertex_ai/")
        );
        if !vertex_wire {
            return None;
        }
        self.vertex.as_ref()
    }
}

pub(super) fn embedding_mocks_resolve(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
) -> Result<bool, EmbeddingError> {
    let (client_response, client_tool_calls) =
        client_mock(&request.passthrough, executor.mock.permission)
            .map_err(|source| EmbeddingError::Body { source })?;
    let resolved = resolve_mock(
        executor.mock.responses.get(&deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        None,
    );
    Ok(resolved.and_then(|plan| plan.response).is_some())
}

pub(crate) fn calls(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    runtimes: Runtimes<'_>,
) -> Arc<EmbeddingCalls> {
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

struct AzureAttempt {
    gateway: Arc<EmbeddingCalls>,
    credentials: Credentials,
}

#[async_trait]
impl EmbeddingCall for AzureAttempt {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        self.gateway.answer(call, Some(&self.credentials)).await
    }
}

async fn azure_embedding(
    executor: &ChatExecutor,
    composition: &Arc<Composition>,
    call: EmbeddingCallInput<'_>,
    credentials: &Credentials,
) -> Result<EmbeddingResult, CallError<EmbeddingError>> {
    let provider =
        Provider::from_deployment(&call.deployment, composition).map_err(embedding_error)?;
    let Provider::Azure(azure) = &provider else {
        return Err(CallError::Mismatched);
    };
    let deployment = Deployment::from_chat(&call.deployment);
    let request = azure_request(call.request.clone(), credentials.clone(), &deployment)?;
    let plan = azure_plan(azure, request).await?;
    let transport = executor
        .client
        .deployments
        .get(&call.deployment.model_id)
        .unwrap_or(&executor.client);
    let started = Instant::now();
    let reply = provider
        .execute(transport, &plan, &deployment)
        .await
        .map_err(embedding_error)?;
    let upstream_time = started.elapsed();
    let upstream_headers = reply.headers().clone();
    let OperationResult::Embedding(response) =
        provider.decode(&plan, reply).map_err(embedding_error)?
    else {
        return Err(CallError::Mismatched);
    };
    Ok(EmbeddingResult {
        response: *response,
        upstream_headers,
        upstream_time,
    })
}

async fn azure_plan(
    azure: &Azure,
    request: Request,
) -> Result<PreparedRequest, CallError<EmbeddingError>> {
    let environment = azure
        .call_composition(&request)
        .await
        .map_err(embedding_error)?;
    let mut prepared = prepare(&environment, request)
        .map_err(OperationError::from)
        .map_err(embedding_error)?;
    // Any configured header may carry a secret, regardless of its name.
    for value in prepared.http.headers.values_mut() {
        value.set_sensitive(true);
    }
    Ok(prepared_request(prepared))
}

fn azure_request(
    mut request: EmbeddingRequest,
    mut credentials: Credentials,
    deployment: &Deployment,
) -> Result<Request, CallError<EmbeddingError>> {
    credentials.api_base = (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone());
    credentials.api_key.clone_from(&deployment.api_key);
    credentials.timeout = Some(deployment.timeout.as_secs_f64());
    credentials.extra_body = request
        .passthrough
        .shift_remove("extra_body")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|source| EmbeddingError::Body { source })?;
    Ok(Request::Embedding(Box::new(AzureCall {
        model: deployment.model.clone(),
        request,
        credentials,
    })))
}

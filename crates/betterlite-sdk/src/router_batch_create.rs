pub(crate) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;

use crate::call_setup::RequestMap;
use crate::router_batch_calls::DeploymentCredentials;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::{Deployment, RouterError, Selection};
use crate::router_completion::{ATTEMPTED_TARGETS, CountKind, ORIGINAL_FUNCTION, RouterCompletion};
use crate::router_generic::ports::{
    GenericAttempt, GenericDeployments, GenericFallbacks, GenericProviders,
};
use crate::router_generic::{
    CACHING, CUSTOM_LLM_PROVIDER, MODEL, RouterGenericParts, SPECIFIC_DEPLOYMENT,
};

// _get_router_metadata_variable_name keeps the batch's own metadata separate from routing metadata.
const METADATA: &str = "litellm_metadata";
const CREDENTIAL_NAME: &str = "litellm_credential_name";

pub struct RouterBatchCreate {
    pub(crate) fallbacks: Arc<dyn GenericFallbacks>,
    pub(crate) attempt: Arc<CreateAttempt>,
}

// The router calls that pick one deployment and call it once: batch create, B8353's batch cancel and vector store create.
pub(crate) enum OneDeploymentCall {
    Create,
    Cancel(Arc<dyn DeploymentCredentials>),
    VectorCreate,
}

impl OneDeploymentCall {
    // the name _update_kwargs_with_deployment and original_function receive
    pub(crate) const fn function_name(&self) -> &'static str {
        match self {
            Self::Create => "_acreate_batch",
            Self::Cancel(_) => "_acancel_batch",
            Self::VectorCreate => "avector_store_create",
        }
    }

    pub(crate) const fn call_type(&self) -> &'static str {
        match self {
            Self::Create => "acreate_batch",
            Self::Cancel(_) => "acancel_batch",
            Self::VectorCreate => "avector_store_create",
        }
    }

    // the fake user message the deployment pick sees
    const fn probe(&self) -> &'static str {
        match self {
            Self::Create => "files-api-fake-text",
            Self::Cancel(_) => "batch-api-fake-text",
            Self::VectorCreate => "vector-store-api-fake-text",
        }
    }
}

pub(crate) struct CreateAttempt {
    pub(crate) completion: RouterCompletion,
    pub(crate) deployments: Arc<dyn GenericDeployments>,
    pub(crate) providers: Arc<dyn GenericProviders>,
    pub(crate) executor: Arc<dyn GenericCallExecutor>,
    pub(crate) call: OneDeploymentCall,
}

impl RouterBatchCreate {
    #[must_use]
    pub fn new(parts: RouterGenericParts, executor: Arc<dyn GenericCallExecutor>) -> Self {
        let attempt = Arc::new(CreateAttempt {
            completion: parts.completion,
            deployments: parts.deployments,
            providers: parts.providers,
            executor,
            call: OneDeploymentCall::Create,
        });
        Self {
            fallbacks: parts.fallbacks,
            attempt,
        }
    }

    // B8353's acancel_batch takes this same walk with its cancel attempt, since _acancel_batch differs only in names and credentials.
    pub async fn acreate_batch(
        &self,
        model: &str,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let function_name = self.attempt.call.function_name();
        request.insert(MODEL.to_owned(), Json::Text(model.to_owned()));
        request.insert(
            ORIGINAL_FUNCTION.to_owned(),
            Json::Text(function_name.to_owned()),
        );
        self.fallbacks
            .update(model, &mut request, METADATA)
            .map_err(router_error)?;
        let run = self.attempt.completion.fallback_run(request);
        let attempt = Arc::clone(&self.attempt);
        self.fallbacks.run(Box::new(run), attempt).await
    }
}

#[async_trait]
impl GenericAttempt for CreateAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<GenericOutcome, GenericError> {
        // Each hop binds its own group outside kwargs, leaving the deployment model for the provider.
        let Some(Json::Text(group)) = request.shift_remove(MODEL) else {
            return Err(GenericError::from(FailureCause::Argument {
                key: MODEL.to_owned(),
                expected: "a string",
            }));
        };
        let mut result = self.create(&group, &mut request).await;
        if let Err(error) = &mut result {
            self.completion.record_count(&group, CountKind::Fail);
            stamp_retry_skip(error, &request);
        }
        result
    }
}

impl CreateAttempt {
    async fn select(
        &self,
        group: &str,
        request: &mut RequestMap,
    ) -> Result<Deployment, GenericError> {
        let specific = match request.shift_remove(SPECIFIC_DEPLOYMENT) {
            Some(Json::Bool(true)) => Some(group),
            None | Some(Json::Null | Json::Bool(false)) => None,
            Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
                return Err(GenericError::from(FailureCause::Argument {
                    key: SPECIFIC_DEPLOYMENT.to_owned(),
                    expected: "a boolean",
                }));
            }
        };
        let message = RequestMap::from([
            (String::from("role"), Json::Text(String::from("user"))),
            (
                String::from("content"),
                Json::Text(String::from(self.call.probe())),
            ),
        ]);
        let messages = Json::List(vec![Json::Object(message)]);
        let selection = Selection(group, &messages, specific, request, None, None);
        self.completion
            .parts
            .routing
            .select(&selection)
            .await
            .map_err(router_error)
    }

    // One pick and one provider call; the caller counts a failure against the group.
    pub(crate) async fn create(
        &self,
        group: &str,
        request: &mut RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let deployment = self.select(group, request).await?;
        let data = self.data(&deployment, group)?;
        let Some(Json::Text(model)) = data.get(MODEL) else {
            return Err(GenericError::from(FailureCause::Argument {
                key: MODEL.to_owned(),
                expected: "a string",
            }));
        };
        self.deployments
            .update(&deployment, request, self.call.function_name())
            .map_err(router_error)?;
        let clients = &self.completion.parts.clients;
        // GenericRequest cannot carry the cached transport, so the provider constructs its own.
        drop(clients.async_client(&deployment, request));
        self.completion.record_count(model, CountKind::Total);
        let provider = self.provider(&data, model)?;
        let slot = clients.slot(&deployment, request).map_err(router_error)?;
        let result = self.execute(&deployment, &data, request, provider).await;
        if let Some(held) = slot {
            held.release();
        }
        let answer = result?;
        self.completion.record_count(model, CountKind::Success);
        let call_type = self.call.call_type();
        tracing::info!("litellm.{call_type}(model={model}) 200 OK");
        Ok(answer)
    }

    // data: the deployment's params, which a cancel overlays with the credentials its id (or the group) resolves to.
    fn data(&self, deployment: &Deployment, group: &str) -> Result<RequestMap, GenericError> {
        let mut data = deployment.litellm_params.clone();
        let OneDeploymentCall::Cancel(credentials) = &self.call else {
            return Ok(data);
        };
        let model_id = match deployment.model_info.get("id") {
            Some(Json::Text(id)) if !id.is_empty() => id.as_str(),
            None | Some(Json::Null | Json::Text(_)) => group,
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(GenericError::from(FailureCause::Argument {
                    key: String::from("model_info.id"),
                    expected: "a string",
                }));
            }
        };
        let resolved = credentials
            .credentials_with_provider(model_id)
            .map_err(router_error)?;
        if let Some(fields) = resolved {
            data.extend(fields);
        }
        data.shift_remove(CREDENTIAL_NAME);
        Ok(data)
    }

    fn provider(&self, data: &RequestMap, model: &str) -> Result<String, GenericError> {
        let inferred = self.providers.provider(data).ok_or_else(|| {
            let details = ResponseDetails::for_provider(
                format!("no provider resolved for batch model {model}"),
                Some(model.to_owned()),
                "",
            );
            ErrorClass::BadRequest(Box::new(details))
        })?;
        match data.get(CUSTOM_LLM_PROVIDER) {
            Some(Json::Text(name)) if !name.is_empty() => Ok(name.clone()),
            None | Some(Json::Null | Json::Text(_)) => Ok(inferred),
            Some(Json::Number(_) | Json::Bool(_) | Json::List(_) | Json::Object(_)) => {
                Err(GenericError::from(FailureCause::Argument {
                    key: CUSTOM_LLM_PROVIDER.to_owned(),
                    expected: "a string",
                }))
            }
        }
    }

    async fn execute(
        &self,
        deployment: &Deployment,
        data: &RequestMap,
        request: &RequestMap,
        provider: String,
    ) -> Result<GenericOutcome, GenericError> {
        self.completion
            .parts
            .routing
            .check(deployment, request)
            .await
            .map_err(router_error)?;
        let mut args = data.clone();
        args.insert(CUSTOM_LLM_PROVIDER.to_owned(), Json::Text(provider));
        args.insert(
            CACHING.to_owned(),
            Json::Bool(self.completion.settings.cache_responses),
        );
        args.shift_remove("client");
        args.extend(request.clone());
        args.shift_remove(ATTEMPTED_TARGETS);
        self.executor
            .call(GenericRequest {
                call_type: String::from(self.call.call_type()),
                args,
            })
            .await
    }
}

fn router_error(error: RouterError) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(error.class),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: None,
        response_headers: error.response_headers,
    }))
}

fn stamp_retry_skip(error: &mut GenericError, request: &RequestMap) {
    let GenericError::Failed(failure) = error else {
        return;
    };
    let Some(Json::Object(info)) = request.get("model_info") else {
        return;
    };
    let Some(Json::Text(id)) = info.get("id") else {
        return;
    };
    if !id.is_empty() {
        failure.retry_skip_deployment_id = Some(id.clone());
    }
}

mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{ResponseDetails, ResponseStatus};
use betterlite_models::decisions::Json;

use crate::call_setup::RequestMap;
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

const ATTEMPT: &str = "_acreate_batch";
// _get_router_metadata_variable_name keeps the batch's own metadata separate from routing metadata.
const METADATA: &str = "litellm_metadata";

pub struct RouterBatchCreate {
    fallbacks: Arc<dyn GenericFallbacks>,
    attempt: Arc<CreateAttempt>,
}

struct CreateAttempt {
    completion: RouterCompletion,
    deployments: Arc<dyn GenericDeployments>,
    providers: Arc<dyn GenericProviders>,
    executor: Arc<dyn GenericCallExecutor>,
}

impl RouterBatchCreate {
    #[must_use]
    pub fn new(parts: RouterGenericParts, executor: Arc<dyn GenericCallExecutor>) -> Self {
        let attempt = Arc::new(CreateAttempt {
            completion: parts.completion,
            deployments: parts.deployments,
            providers: parts.providers,
            executor,
        });
        Self {
            fallbacks: parts.fallbacks,
            attempt,
        }
    }

    pub async fn acreate_batch(
        &self,
        model: &str,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        request.insert(MODEL.to_owned(), Json::Text(model.to_owned()));
        request.insert(ORIGINAL_FUNCTION.to_owned(), Json::Text(ATTEMPT.to_owned()));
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
        let group = take_model(&mut request)?;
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
                Json::Text(String::from("files-api-fake-text")),
            ),
        ]);
        let messages = Json::List(vec![Json::Object(message)]);
        let selection = Selection(group, &messages, specific, request, None);
        self.completion
            .parts
            .routing
            .select(&selection)
            .await
            .map_err(router_error)
    }

    async fn create(
        &self,
        group: &str,
        request: &mut RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let deployment = self.select(group, request).await?;
        let data = &deployment.litellm_params;
        let Some(Json::Text(model)) = data.get(MODEL) else {
            return Err(GenericError::from(FailureCause::Argument {
                key: MODEL.to_owned(),
                expected: "a string",
            }));
        };
        self.deployments
            .update(&deployment, request, ATTEMPT)
            .map_err(router_error)?;
        let clients = &self.completion.parts.clients;
        // GenericRequest cannot carry the cached transport, so the provider constructs its own.
        drop(clients.async_client(&deployment, request));
        self.completion.record_count(model, CountKind::Total);
        let provider = self.provider(data, model)?;
        let slot = clients.slot(&deployment, request).map_err(router_error)?;
        let result = self.execute(&deployment, request, provider).await;
        if let Some(held) = slot {
            held.release();
        }
        let answer = result?;
        self.completion.record_count(model, CountKind::Success);
        tracing::info!("litellm.acreate_batch(model={model}) 200 OK");
        Ok(answer)
    }

    fn provider(&self, data: &RequestMap, model: &str) -> Result<String, GenericError> {
        let inferred = self.providers.provider(data).ok_or_else(|| {
            ErrorClass::BadRequest(Box::new(ResponseDetails {
                message: format!("no provider resolved for batch model {model}"),
                model: Some(model.to_owned()),
                provider: Some(String::new()),
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
                status: ResponseStatus::default(),
            }))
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
        request: &RequestMap,
        provider: String,
    ) -> Result<GenericOutcome, GenericError> {
        self.completion
            .parts
            .routing
            .check(deployment, request)
            .await
            .map_err(router_error)?;
        let mut args = deployment.litellm_params.clone();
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
                call_type: String::from("acreate_batch"),
                args,
            })
            .await
    }
}

fn take_model(request: &mut RequestMap) -> Result<String, GenericError> {
    match request.shift_remove(MODEL) {
        Some(Json::Text(group)) => Ok(group),
        None
        | Some(Json::Bool(_) | Json::Null | Json::Number(_) | Json::Object(_) | Json::List(_)) => {
            Err(GenericError::from(FailureCause::Argument {
                key: MODEL.to_owned(),
                expected: "a string",
            }))
        }
    }
}

fn router_error(error: RouterError) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(error.class),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: None,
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

pub(crate) mod call;
pub(crate) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;

use self::call::OneDeploymentCall;
use crate::call_setup::RequestMap;
use crate::router_batch_retrieve::{probe_messages, specific_flag};
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::HookStamps;
use crate::router_completion::types::{Deployment, RouterError, Selection};
use crate::router_completion::{ATTEMPTED_TARGETS, CountKind, ORIGINAL_FUNCTION, RouterCompletion};
use crate::router_generic::ports::{
    AttemptFailure, AttemptSuccess, GenericAttempt, GenericDeployments, GenericFallbacks,
    GenericProviders,
};
use crate::router_generic::{CACHING, CUSTOM_LLM_PROVIDER, MODEL, RouterGenericParts};

const CREDENTIAL_NAME: &str = "litellm_credential_name";

pub struct RouterBatchCreate {
    pub(crate) fallbacks: Arc<dyn GenericFallbacks>,
    pub(crate) attempt: Arc<CreateAttempt>,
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

    // B8353's acancel_batch and acreate_file take this same walk with their own attempts, since they differ only in names, credentials and the deployments they call.
    pub async fn acreate_batch(
        &self,
        model: &str,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let names = self.attempt.call.names();
        request.insert(MODEL.to_owned(), Json::Text(model.to_owned()));
        request.insert(
            ORIGINAL_FUNCTION.to_owned(),
            Json::Text(names.original_function.to_owned()),
        );
        self.fallbacks
            .update(model, &mut request, names.metadata_key)
            .map_err(router_error)?;
        let run = self.attempt.completion.fallback_run(request, None);
        let attempt = Arc::clone(&self.attempt);
        self.fallbacks.run(Box::new(run), attempt).await
    }
}

#[async_trait]
impl GenericAttempt for CreateAttempt {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.call_for_retry(request)
            .await
            .map(|answer| answer.outcome)
            .map_err(|failure| failure.error)
    }

    async fn call_for_retry(
        &self,
        mut request: RequestMap,
    ) -> Result<AttemptSuccess, AttemptFailure> {
        let Some(Json::Text(group)) = request.shift_remove(MODEL) else {
            return Err(AttemptFailure::from(argument(MODEL, "a string")));
        };
        let mut result = match &self.call {
            OneDeploymentCall::File(uploads) => AttemptSuccess::with_stamps(
                uploads.upload_all(self, &group, &mut request).await,
                HookStamps::default(),
            ),
            OneDeploymentCall::Create
            | OneDeploymentCall::Cancel(_)
            | OneDeploymentCall::VectorCreate => self.create_for_retry(&group, &mut request).await,
        };
        if let Err(failure) = &mut result {
            self.completion.record_count(&group, CountKind::Fail);
            // _acreate_file stamps no deployment: each upload updates its own copy of the kwargs
            if !matches!(self.call, OneDeploymentCall::File(_)) {
                stamp_retry_skip(&mut failure.error, &request);
            }
        }
        result
    }
}

impl CreateAttempt {
    pub(crate) async fn create(
        &self,
        group: &str,
        request: &mut RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        self.create_for_retry(group, request)
            .await
            .map(|answer| answer.outcome)
            .map_err(|failure| failure.error)
    }

    async fn create_for_retry(
        &self,
        group: &str,
        request: &mut RequestMap,
    ) -> Result<AttemptSuccess, AttemptFailure> {
        let specific = specific_flag(request)?.and_then(|flag| flag.then_some(group));
        let mut messages = Json::List(Vec::from(probe_messages(self.call.names().probe)));
        let selection = Selection(group, &messages, specific, request, None, None);
        let parts = &self.completion.parts;
        let picked = parts
            .routing
            .select_for_retry(&selection)
            .await
            .map_err(|failure| AttemptFailure {
                error: router_error(*failure.error),
                stamps: failure.pre_routing,
            })?;
        let deployment = picked.apply(request, &mut messages);
        let stamps = parts.stamps.pre_routing_stamps(request);
        AttemptSuccess::with_stamps(self.send(group, request, &deployment).await, stamps)
    }

    async fn send(
        &self,
        group: &str,
        request: &mut RequestMap,
        deployment: &Deployment,
    ) -> Result<GenericOutcome, GenericError> {
        let data = self.data(deployment, group)?;
        let model = deployment_model(&data)?;
        self.deployments
            .update(deployment, request, self.call.names().function_name)
            .map_err(router_error)?;
        let clients = &self.completion.parts.clients;
        drop(clients.async_client(deployment, request));
        self.completion.record_count(model, CountKind::Total);
        let provider = self.provider(&data, model)?;
        self.held_call(deployment, &data, request, provider).await
    }

    // _deployment_slot around the provider call, then the success count and the 200 line under the deployment model.
    pub(crate) async fn held_call(
        &self,
        deployment: &Deployment,
        data: &RequestMap,
        request: &RequestMap,
        provider: String,
    ) -> Result<GenericOutcome, GenericError> {
        let model = deployment_model(data)?;
        let clients = &self.completion.parts.clients;
        let slot = clients.slot(deployment, request).map_err(router_error)?;
        let result = self.execute(deployment, data, request, provider).await;
        if let Some(held) = slot {
            held.release();
        }
        let answer = result?;
        self.completion.record_count(model, CountKind::Success);
        let call_type = self.call.names().call_type;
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
        Ok(declared_provider(data)?.map_or(inferred, str::to_owned))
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
                call_type: String::from(self.call.names().call_type),
                args,
                logging: None,
                caller: None,
            })
            .await
    }
}

pub(crate) fn router_error(error: RouterError) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(error.class),
        failed_deployment_id: error.failed_deployment_id,
        retry_skip_deployment_id: None,
        response_headers: error.response_headers,
    }))
}

pub(crate) fn deployment_model(data: &RequestMap) -> Result<&str, GenericError> {
    let Some(Json::Text(model)) = data.get(MODEL) else {
        return Err(argument(MODEL, "a string"));
    };
    Ok(model.as_str())
}

// the deployment's own custom_llm_provider, which wins over the inferred one when it is set
pub(crate) fn declared_provider(data: &RequestMap) -> Result<Option<&str>, GenericError> {
    match data.get(CUSTOM_LLM_PROVIDER) {
        Some(Json::Text(name)) if !name.is_empty() => Ok(Some(name.as_str())),
        None | Some(Json::Null | Json::Text(_)) => Ok(None),
        Some(Json::Number(_) | Json::Bool(_) | Json::List(_) | Json::Object(_)) => {
            Err(argument(CUSTOM_LLM_PROVIDER, "a string"))
        }
    }
}

pub(crate) fn argument(key: &str, expected: &'static str) -> GenericError {
    GenericError::from(FailureCause::Argument {
        key: key.to_owned(),
        expected,
    })
}

fn stamp_retry_skip(error: &mut GenericError, request: &RequestMap) {
    if let GenericError::Failed(failure) = error
        && let Some(Json::Object(info)) = request.get("model_info")
        && let Some(Json::Text(id)) = info.get("id")
        && !id.is_empty()
    {
        failure.retry_skip_deployment_id = Some(id.clone());
    }
}

mod tests;

use std::cmp::min_by_key;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_redact::structured::redact::redact_credentials_in_payload;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use thiserror::Error;

use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::DeploymentClients;
use crate::router_completion::types::{Deployment, RouterError};
use crate::router_completion::{ORIGINAL_FUNCTION, RouterCompletionParts};
use crate::router_generic::ports::GenericProviders;
use crate::router_generic::{CUSTOM_LLM_PROVIDER, MODEL, SPECIFIC_DEPLOYMENT};

const CALL: &str = "aretrieve_batch";
// _get_router_metadata_variable_name puts batch routing data outside the caller's metadata.
const METADATA: &str = "litellm_metadata";
const GROUP: &str = "model_group";

#[derive(Debug, Error)]
#[error(transparent)]
pub struct ModelListError(#[from] pub RouterError);

#[derive(Debug, Error)]
#[error(transparent)]
pub struct HealthyListError(#[from] pub RouterError);

// The same catalog that lists deployments supplies B6021's provider lookup.
pub trait ModelDeploymentList: GenericProviders {
    fn model_list(&self, model_name: Option<&str>) -> Result<Vec<Deployment>, ModelListError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum HealthyAnswer {
    One(Box<Deployment>),
    Many(Vec<Deployment>),
}

#[async_trait]
pub trait HealthyDeploymentList: Send + Sync {
    async fn healthy_deployments(
        &self,
        model: Option<&str>,
        messages: &[Json],
        specific_deployment: Option<bool>,
        request: &RequestMap,
    ) -> Result<HealthyAnswer, HealthyListError>;
}

#[derive(Debug, Error)]
pub enum BatchRetrieveError {
    #[error(transparent)]
    Models(#[from] ModelListError),
    #[error(transparent)]
    Healthy(#[from] HealthyListError),
    #[error("No healthy deployments found.")]
    Empty,
    #[error("Unable to find batch in any model. Received errors - []")]
    NoBatch,
    #[error("Model not found in litellm_params for deployment: {0}")]
    MissingModel(String),
    #[error(transparent)]
    Attempt(#[from] GenericError),
}

pub struct RouterBatchRetrieve {
    clients: Arc<dyn DeploymentClients>,
    models: Arc<dyn ModelDeploymentList>,
    healthy: Arc<dyn HealthyDeploymentList>,
    executor: Arc<dyn GenericCallExecutor>,
}

impl RouterBatchRetrieve {
    #[must_use]
    pub fn new(
        parts: &RouterCompletionParts,
        models: Arc<dyn ModelDeploymentList>,
        healthy: Arc<dyn HealthyDeploymentList>,
        executor: Arc<dyn GenericCallExecutor>,
    ) -> Self {
        Self {
            clients: Arc::clone(&parts.clients),
            models,
            healthy,
            executor,
        }
    }

    pub async fn aretrieve_batch(
        &self,
        model: Option<&str>,
        mut request: RequestMap,
    ) -> Result<Json, BatchRetrieveError> {
        let deployments = self.deployments(model, &mut request).await?;
        if deployments.is_empty() {
            return Err(BatchRetrieveError::Empty);
        }
        let mut pending = FuturesUnordered::new();
        for (index, deployment) in deployments.into_iter().enumerate() {
            let attempt = self.retrieve(model, deployment, &request);
            pending.push(async move { (index, attempt.await) });
        }
        // gather returns batches in list order, but each exception is recorded when its try finishes.
        let mut batch = None;
        let mut first_error = None;
        while let Some((index, result)) = pending.next().await {
            match result {
                Ok(Some(body)) => {
                    let candidate = (index, body);
                    batch = Some(match batch {
                        None => candidate,
                        Some(previous) => min_by_key(previous, candidate, |entry| entry.0),
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        batch
            .map(|(_, body)| body)
            .ok_or_else(|| first_error.unwrap_or(BatchRetrieveError::NoBatch))
    }

    async fn deployments(
        &self,
        model: Option<&str>,
        request: &mut RequestMap,
    ) -> Result<Vec<Deployment>, BatchRetrieveError> {
        let Some(name) = model else {
            return Ok(self.models.model_list(None)?);
        };
        let specific = specific_flag(request)?;
        let messages = probe_messages("retrieve-api-fake-text");
        let answer = self
            .healthy
            .healthy_deployments(Some(name), &messages, specific, request)
            .await?;
        Ok(match answer {
            HealthyAnswer::One(single) => vec![*single],
            HealthyAnswer::Many(pool) => pool,
        })
    }

    async fn retrieve(
        &self,
        model: Option<&str>,
        deployment: Deployment,
        request: &RequestMap,
    ) -> Result<Option<Json>, BatchRetrieveError> {
        let provider = self.provider(&deployment)?;
        let mut copy = request.clone();
        let original = copy.insert(ORIGINAL_FUNCTION.to_owned(), Json::Text(CALL.to_owned()));
        self.clients
            .update(&deployment, &mut copy)
            .map_err(|error| GenericError::from(error.class))?;
        if let Some(value) = original {
            copy.insert(ORIGINAL_FUNCTION.to_owned(), value);
        } else {
            copy.shift_remove(ORIGINAL_FUNCTION);
        }
        fill_group(&mut copy, model.unwrap_or(&deployment.model_name))?;
        copy.shift_remove(CUSTOM_LLM_PROVIDER);
        let mut args = deployment.litellm_params;
        args.shift_remove(CUSTOM_LLM_PROVIDER);
        args.insert(CUSTOM_LLM_PROVIDER.to_owned(), Json::Text(provider));
        args.extend(copy);
        let call = GenericRequest {
            call_type: CALL.to_owned(),
            args,
            logging: None,
            caller: None,
        };
        match self.executor.call(call).await? {
            GenericOutcome::Json(body) => Ok(Some(body)),
            GenericOutcome::Stream(mut stream) => {
                stream.close().await;
                Ok(None)
            }
            GenericOutcome::Bytes(_) | GenericOutcome::Http(_) => Ok(None),
        }
    }

    fn provider(&self, deployment: &Deployment) -> Result<String, BatchRetrieveError> {
        let params = &deployment.litellm_params;
        let model = match params.get(MODEL) {
            Some(Json::Text(name)) => name,
            Some(Json::Null) | None => return Err(missing_model(deployment)),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(argument("litellm_params.model", "a string"));
            }
        };
        match params.get(CUSTOM_LLM_PROVIDER) {
            Some(Json::Text(name)) if !name.is_empty() => return Ok(name.clone()),
            None | Some(Json::Null | Json::Text(_)) => {}
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(argument(CUSTOM_LLM_PROVIDER, "a string"));
            }
        }
        let lookup = RequestMap::from([(MODEL.to_owned(), Json::Text(model.clone()))]);
        self.models.provider(&lookup).ok_or_else(|| {
            let details = ResponseDetails::<400>::for_provider(
                format!("No provider for model {model}"),
                Some(model.clone()),
                "",
            );
            BatchRetrieveError::Attempt(GenericError::from(ErrorClass::BadRequest(Box::new(
                details,
            ))))
        })
    }
}

fn fill_group(request: &mut RequestMap, model: &str) -> Result<(), BatchRetrieveError> {
    let bucket = request.entry(METADATA.to_owned()).or_insert(Json::Null);
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(RequestMap::new());
    }
    let Json::Object(metadata) = bucket else {
        return Err(argument(METADATA, "an object"));
    };
    match metadata.get(GROUP) {
        Some(Json::Text(value)) if !value.is_empty() => {}
        None | Some(Json::Null | Json::Text(_)) => {
            metadata.insert(GROUP.to_owned(), Json::Text(model.to_owned()));
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(argument("litellm_metadata.model_group", "a string"));
        }
    }
    Ok(())
}

fn argument(key: &str, expected: &'static str) -> BatchRetrieveError {
    BatchRetrieveError::Attempt(GenericError::from(FailureCause::Argument {
        key: key.to_owned(),
        expected,
    }))
}

fn missing_model(deployment: &Deployment) -> BatchRetrieveError {
    let fields = RequestMap::from([
        (
            String::from("model_name"),
            Json::Text(deployment.model_name.clone()),
        ),
        (
            String::from("litellm_params"),
            Json::Object(deployment.litellm_params.clone()),
        ),
        (
            String::from("model_info"),
            Json::Object(deployment.model_info.clone()),
        ),
    ]);
    let safe = serde_json::to_value(fields)
        .ok()
        .and_then(|value| value.as_object().map(redact_credentials_in_payload))
        .map_or_else(|| deployment.model_name.clone(), |value| value.to_string());
    BatchRetrieveError::MissingModel(safe)
}

// async_get_healthy_deployments' specific_deployment, popped from the kwargs before the list is asked for.
pub(crate) fn specific_flag(request: &mut RequestMap) -> Result<Option<bool>, GenericError> {
    match request.shift_remove(SPECIFIC_DEPLOYMENT) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(flag)) => Ok(Some(flag)),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(GenericError::from(FailureCause::Argument {
                key: SPECIFIC_DEPLOYMENT.to_owned(),
                expected: "a boolean",
            }))
        }
    }
}

// The fake user message a files or batch call shows the deployment pick in place of a prompt.
pub(crate) fn probe_messages(content: &str) -> [Json; 1] {
    [Json::Object(RequestMap::from([
        (String::from("role"), Json::Text(String::from("user"))),
        (String::from("content"), Json::Text(content.to_owned())),
    ]))]
}

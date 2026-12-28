use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::operation::embedding::{EmbeddingCall, EmbeddingCallInput, EmbeddingFailure};
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingRequest};
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use crate::app::inference::completion_target::targets::DeploymentPick;

pub(crate) struct CacheEmbedding {
    pub(crate) gateway: Arc<dyn EmbeddingCall>,
    pub(crate) deployments: Arc<dyn DeploymentPick>,
    pub(crate) redactor: Arc<Redactor>,
}

#[async_trait]
impl GenericCallExecutor for CacheEmbedding {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let mut deployment = self
            .deployments
            .pick(&request.args)
            .map_err(|error| GenericError::from(error.class))?;
        if let Some(Json::Number(value)) = request.args.get("timeout")
            && let Some(seconds) = value.as_f64()
            && let Ok(timeout) = Duration::try_from_secs_f64(seconds)
        {
            deployment.timeout = timeout;
            deployment.timeout_seconds = seconds;
        }
        let body = plain_request(request.args)?;
        let result = self
            .gateway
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

pub(in crate::shared_ports) fn plain_request(
    mut args: RequestMap,
) -> Result<EmbeddingRequest, GenericError> {
    let Some(Json::Text(model)) = args.shift_remove("model") else {
        return Err(GenericError::from(plain_error(
            "the cache embedding model must be text",
        )));
    };
    let Some(Json::Text(input)) = args.shift_remove("input") else {
        return Err(GenericError::from(plain_error(
            "the cache embedding input must be text",
        )));
    };
    // The router consumes metadata separately, and the gateway owns the selected deployment.
    Ok(EmbeddingRequest {
        model: Some(model),
        input: EmbeddingInput::Text(input),
        encoding_format: None,
        dimensions: None,
        user: None,
        passthrough: Default::default(),
    })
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

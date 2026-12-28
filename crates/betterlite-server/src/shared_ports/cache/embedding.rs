use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingRequest as DispatchEmbeddingRequest, EmbeddingRoute, route_error,
};
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::{Payload, SensitiveDataMasker};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::CallFailure;
use crate::routes::chat::provider_fields::provider_body;
use crate::routes::embeddings::{dispatch_embedding, failed_route, parse_request};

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
        set_cache_timeout(&mut deployment, &request.args);
        let body = parse_cache_body(&request.args).map_err(|error| {
            embedding_failure(route_error(&error, &self.redactor), &self.redactor)
        })?;
        let operation = DispatchEmbeddingRequest {
            call_id: resolve_call_id(None),
            model_id: deployment.model_id.clone(),
            request: Box::new(body),
            calls: Arc::clone(&self.gateway),
        };
        let dispatch = Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        );
        let result = dispatch_embedding(&dispatch, operation, None)
            .await
            .map_err(|error| dispatch_failure(error, &self.redactor))?;
        let reply = serde_json::to_value(result.response)
            .and_then(serde_json::from_value)
            .map_err(|_error| GenericError::from(plain_error("invalid gateway embedding reply")))?;
        Ok(GenericOutcome::Json(reply))
    }
}

fn set_cache_timeout(deployment: &mut ChatDeployment, args: &RequestMap) {
    if let Some(Json::Number(value)) = args.get("timeout")
        && let Some(seconds) = value.as_f64()
        && let Ok(timeout) = Duration::try_from_secs_f64(seconds)
    {
        deployment.timeout = timeout;
        deployment.timeout_seconds = seconds;
    }
}

pub(in crate::shared_ports) fn parse_cache_body(
    args: &RequestMap,
) -> Result<EmbeddingRequest, EmbeddingError> {
    let merged: Object = serde_json::to_value(args)
        .and_then(serde_json::from_value)
        .map_err(|source| EmbeddingError::Body { source })?;
    let mut body = Payload::Object(provider_body(&merged, &merged, []));
    drop_sensitive_fields(&mut body);
    let bytes = serde_json::to_vec(&body).map_err(|source| EmbeddingError::Body { source })?;
    parse_request(&bytes)
}

fn drop_sensitive_fields(body: &mut Payload) {
    let masker = SensitiveDataMasker::default();
    let mut pending = vec![body];
    while let Some(value) = pending.pop() {
        match value {
            Payload::Object(fields) => {
                fields.retain(|name, _| !masker.is_sensitive_key(name, &[]));
                pending.extend(fields.values_mut());
            }
            Payload::Array(items) => pending.extend(items),
            Payload::Null | Payload::Bool(_) | Payload::Number(_) | Payload::String(_) => (),
        }
    }
}

fn dispatch_failure(failure: CallFailure<DispatchError>, redactor: &Redactor) -> GenericError {
    match failure {
        CallFailure::Call(error) => embedding_failure(failed_route(error, redactor), redactor),
        CallFailure::Hook(error) => GenericError::from(plain_error(
            &redactor.redact_internal_details(&error.to_string()),
        )),
    }
}

fn embedding_failure(route: EmbeddingRoute, redactor: &Redactor) -> GenericError {
    let facts = extract_facts(&[], Some(route.failure.status));
    let message = redactor.redact_internal_details(&route.message);
    GenericError::from(
        status_error_class(&facts, &message, "", None, None)
            .unwrap_or_else(|| plain_error(&message)),
    )
}

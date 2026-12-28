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
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use serde::Serialize;

use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::CallFailure;
use crate::routes::embeddings::{dispatch_embedding, failed_route, parse_request};

pub(crate) mod direct;

use self::direct::DirectEmbedding;

#[derive(Serialize)]
struct ClientBody<'request> {
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'request Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<&'request Json>,
}

pub(crate) struct CacheEmbedding {
    pub(crate) gateway: Arc<dyn EmbeddingCall>,
    pub(crate) deployments: Arc<dyn DeploymentPick>,
    pub(crate) direct: DirectEmbedding,
    pub(crate) redactor: Arc<Redactor>,
}

#[async_trait]
impl GenericCallExecutor for CacheEmbedding {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let (mut deployment, calls) = self.target(&request.args)?;
        set_cache_timeout(&mut deployment, &request.args);
        let body = client_request(&request.args).map_err(|error| {
            embedding_failure(&route_error(&error, &self.redactor), &self.redactor)
        })?;
        let operation = DispatchEmbeddingRequest {
            call_id: resolve_call_id(None),
            model_id: deployment.model_id.clone(),
            request: Box::new(body),
            calls,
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

impl CacheEmbedding {
    fn target(
        &self,
        args: &RequestMap,
    ) -> Result<(ChatDeployment, Arc<dyn EmbeddingCall>), GenericError> {
        if !matches!(args.get("model_info"), Some(Json::Object(_))) {
            return self.direct.pick(args, self.deployments.client());
        }
        let deployment = self
            .deployments
            .pick(args)
            .map_err(|error| GenericError::from(error.class))?;
        Ok((deployment, Arc::clone(&self.gateway)))
    }
}

pub(in crate::shared_ports) fn client_request(
    args: &RequestMap,
) -> Result<EmbeddingRequest, EmbeddingError> {
    // The router uses cache metadata before the gateway prepares the provider request.
    let body = ClientBody {
        model: args.get("model"),
        input: args.get("input"),
    };
    let bytes = serde_json::to_vec(&body).map_err(|source| EmbeddingError::Body { source })?;
    parse_request(&bytes)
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

fn dispatch_failure(failure: CallFailure<DispatchError>, redactor: &Redactor) -> GenericError {
    match failure {
        CallFailure::Call(error) => embedding_failure(&failed_route(error, redactor), redactor),
        CallFailure::Hook(error) => GenericError::from(plain_error(
            &redactor.redact_internal_details(&error.to_string()),
        )),
    }
}

fn embedding_failure(route: &EmbeddingRoute, redactor: &Redactor) -> GenericError {
    let facts = extract_facts(&[], Some(route.failure.status));
    let message = redactor.redact_internal_details(&route.message);
    GenericError::from(
        status_error_class(&facts, &message, "", None, None)
            .unwrap_or_else(|| plain_error(&message)),
    )
}

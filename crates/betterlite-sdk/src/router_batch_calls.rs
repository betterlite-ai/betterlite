mod list;

mod tests;

use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use self::list::list_batches;
use crate::call_setup::RequestMap;
use crate::router_batch_create::{CreateAttempt, OneDeploymentCall, RouterBatchCreate};
use crate::router_batch_retrieve::{
    BatchRetrieveError, HealthyDeploymentList, ModelDeploymentList, RouterBatchRetrieve,
};
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome};
use crate::router_completion::CountKind;
use crate::router_completion::types::RouterError;
use crate::router_generic::RouterGenericParts;
use crate::router_single_calls::support::generic_from_router;

const RETRIEVE: &str = "aretrieve_batch";
const LIST: &str = "alist_batches";

// B303's get_deployment_credentials_with_provider, a port because betterlite-sdk cannot depend on betterlite-router.
pub trait DeploymentCredentials: Send + Sync {
    fn credentials_with_provider(&self, model_id: &str) -> Result<Option<JsonObject>, RouterError>;
}

// B10142's model list and healthy deployment list, and B303's credential lookup, which the batch calls read beside the generic parts.
pub struct BatchCallPorts {
    pub models: Arc<dyn ModelDeploymentList>,
    pub healthy: Arc<dyn HealthyDeploymentList>,
    pub credentials: Arc<dyn DeploymentCredentials>,
}

// The two batch calls that run B10143's fallback walk over one picked deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchCall {
    Create,
    Cancel,
}

// Router's batch and vector store create calls over B6020's services and one B10154 executor per call type.
pub struct RouterBatchCalls {
    parts: RouterGenericParts,
    ports: BatchCallPorts,
    executors: GenericExecutors,
}

impl RouterBatchCalls {
    pub fn new(
        parts: RouterGenericParts,
        ports: BatchCallPorts,
        executors: Vec<(String, Arc<dyn GenericCallExecutor>)>,
    ) -> Result<Self, DuplicateCallType> {
        let registry = GenericExecutors::new(executors)?;
        Ok(Self {
            parts,
            ports,
            executors: registry,
        })
    }

    // Router.acreate_batch and Router.acancel_batch: B10143's fallback walk over one picked deployment, whose credentials a cancel merges in.
    pub async fn batch_call(
        &self,
        call: BatchCall,
        model: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let picked = match call {
            BatchCall::Create => OneDeploymentCall::Create,
            BatchCall::Cancel => OneDeploymentCall::Cancel(Arc::clone(&self.ports.credentials)),
        };
        let attempt = self.attempt(picked)?;
        let walk = RouterBatchCreate {
            fallbacks: Arc::clone(&self.parts.fallbacks),
            attempt: Arc::new(attempt),
        };
        walk.acreate_batch(model, request).await
    }

    // Router.aretrieve_batch: B10142's search across deployments over this object's aretrieve_batch executor.
    pub async fn aretrieve_batch(
        &self,
        model: Option<&str>,
        request: RequestMap,
    ) -> Result<Json, BatchRetrieveError> {
        let executor = self.executors.executor(RETRIEVE)?;
        let models = Arc::clone(&self.ports.models);
        let healthy = Arc::clone(&self.ports.healthy);
        let parts = &self.parts.completion.parts;
        let retrieve = RouterBatchRetrieve::new(parts, models, healthy, executor);
        retrieve.aretrieve_batch(model, request).await
    }

    // Router.avector_store_create with a model: one pick and one call, with no fallback walk and no retry skip stamp.
    pub async fn avector_store_create(
        &self,
        model: &str,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let attempt = self.attempt(OneDeploymentCall::VectorCreate)?;
        let result = attempt.create(model, &mut request).await;
        if result.is_err() {
            attempt.completion.record_count(model, CountKind::Fail);
        }
        result
    }

    // Router.alist_batches: get_model_list always answers a list at the pin, so an unknown group merges no pages.
    pub async fn alist_batches(
        &self,
        model: &str,
        request: &RequestMap,
    ) -> Result<Json, GenericError> {
        let executor = self.executors.executor(LIST)?;
        let deployments = self
            .ports
            .models
            .model_list(Some(model))
            .map_err(|error| generic_from_router(error.0, None))?;
        Ok(list_batches(executor.as_ref(), deployments, request).await)
    }

    fn attempt(&self, call: OneDeploymentCall) -> Result<CreateAttempt, GenericError> {
        let executor = self.executors.executor(call.call_type())?;
        Ok(CreateAttempt {
            completion: self.parts.completion.clone(),
            deployments: Arc::clone(&self.parts.deployments),
            providers: Arc::clone(&self.parts.providers),
            executor,
            call,
        })
    }
}

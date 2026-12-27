pub(crate) mod file;
mod list;

mod tests;

use std::sync::Arc;

use betterlite_core::api::batch_records::BatchRecords;
use betterlite_core::api::response_synthetic_events::python_value::has_content;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolvedModel;

use self::file::FileUploads;
use self::list::list_batches;
use crate::call_setup::RequestMap;
use crate::router_batch_create::call::OneDeploymentCall;
use crate::router_batch_create::{CreateAttempt, RouterBatchCreate};
use crate::router_batch_retrieve::{
    BatchRetrieveError, HealthyDeploymentList, ModelDeploymentList, RouterBatchRetrieve,
};
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::CountKind;
use crate::router_completion::types::RouterError;
use crate::router_generic::{CUSTOM_LLM_PROVIDER, RouterGenericParts};
use crate::router_single_calls::CLIENT;
use crate::router_single_calls::support::generic_from_router;

const RETRIEVE: &str = "aretrieve_batch";
const LIST: &str = "alist_batches";

// B303's get_deployment_credentials_with_provider, a port because betterlite-sdk cannot depend on betterlite-router.
pub trait DeploymentCredentials: Send + Sync {
    fn credentials_with_provider(&self, model_id: &str) -> Result<Option<JsonObject>, RouterError>;
}

// B014's get_llm_provider on a deployment's model and custom_llm_provider, a port because only the router holds the resolution context.
pub trait LlmProviderLookup: Send + Sync {
    fn get_llm_provider(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<ResolvedModel, RouterError>;
}

// B10142's model list and healthy deployment list, B303's credential lookup, B014's provider lookup and B1035's JSONL rewrite, which the batch and file calls read beside the generic parts.
pub struct BatchCallPorts {
    pub models: Arc<dyn ModelDeploymentList>,
    pub healthy: Arc<dyn HealthyDeploymentList>,
    pub credentials: Arc<dyn DeploymentCredentials>,
    pub llm_providers: Arc<dyn LlmProviderLookup>,
    pub records: BatchRecords,
}

// The calls that run B10143's fallback walk: batch create and cancel on one picked deployment, and the file upload to every healthy deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchCall {
    Create,
    Cancel,
    File,
}

// Router's batch and vector store create calls over B6020's services and one B10154 executor per call type.
pub struct RouterBatchCalls {
    parts: RouterGenericParts,
    ports: BatchCallPorts,
    executors: GenericExecutors,
}

impl RouterBatchCalls {
    pub fn new(
        generic: RouterGenericParts,
        ports: BatchCallPorts,
        executors: Vec<(String, Arc<dyn GenericCallExecutor>)>,
    ) -> Result<Self, DuplicateCallType> {
        let registry = GenericExecutors::new(executors)?;
        Ok(Self {
            parts: generic,
            ports,
            executors: registry,
        })
    }

    // Router.acreate_batch, Router.acancel_batch and Router.acreate_file: B10143's fallback walk; a cancel merges the deployment credentials in, and a file upload asks the healthy list for its deployments.
    pub async fn batch_call(
        &self,
        call: BatchCall,
        model: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let attempt = self.attempt(self.walked(call))?;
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

    // Router.avector_store_create: with a model, one pick and one call, with no fallback walk and no retry skip stamp.
    pub async fn avector_store_create(
        &self,
        model: Option<&str>,
        mut request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        // the factory wrapper binds custom_llm_provider and puts it back into kwargs only when it is truthy, before the model branch
        if !request.get(CUSTOM_LLM_PROVIDER).is_some_and(has_content) {
            request.shift_remove(CUSTOM_LLM_PROVIDER);
        }
        let Some(group) = model else {
            // the call type table's vector store branch sees no model in kwargs, so it is the SDK call itself without client
            let call_type = OneDeploymentCall::VectorCreate.names().call_type;
            let executor = self.executors.executor(call_type)?;
            request.shift_remove(CLIENT);
            let direct = GenericRequest {
                call_type: call_type.to_owned(),
                args: request,
                logging: None,
                caller: None,
            };
            return executor.call(direct).await;
        };
        let attempt = self.attempt(OneDeploymentCall::VectorCreate)?;
        let result = attempt.create(group, &mut request).await;
        if result.is_err() {
            attempt.completion.record_count(group, CountKind::Fail);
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

    // the attempt a walked call runs, with the ports a cancel or a file upload reads beside the parts
    fn walked(&self, call: BatchCall) -> OneDeploymentCall {
        match call {
            BatchCall::Create => OneDeploymentCall::Create,
            BatchCall::Cancel => OneDeploymentCall::Cancel(Arc::clone(&self.ports.credentials)),
            BatchCall::File => OneDeploymentCall::File(Box::new(FileUploads {
                healthy: Arc::clone(&self.ports.healthy),
                llm_providers: Arc::clone(&self.ports.llm_providers),
                records: self.ports.records,
            })),
        }
    }

    fn attempt(&self, call: OneDeploymentCall) -> Result<CreateAttempt, GenericError> {
        let executor = self.executors.executor(call.names().call_type)?;
        Ok(CreateAttempt {
            completion: self.parts.completion.clone(),
            deployments: Arc::clone(&self.parts.deployments),
            providers: Arc::clone(&self.parts.providers),
            executor,
            call,
        })
    }
}

#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ProviderIdentity, ResolvedModel};

use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_batch_calls::{DeploymentCredentials, LlmProviderLookup};
use crate::router_batch_retrieve::{
    HealthyAnswer, HealthyDeploymentList, HealthyListError, ModelDeploymentList, ModelListError,
};
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::{DeploymentClients, Routing};
use crate::router_completion::types::{
    CallCounts, Deployment, DeploymentSlot, FallbackRun, RouterError, Selection,
};
use crate::router_generic::ports::{
    GenericAttempt, GenericDeployments, GenericFallbacks, GenericProviders,
};

pub(super) const ALL_CALLS: [&str; 6] = [
    "acreate_file",
    "acreate_batch",
    "aretrieve_batch",
    "acancel_batch",
    "alist_batches",
    "avector_store_create",
];

// What one walk saw before its attempt: the model, the metadata key and original_function.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Prepared {
    pub(super) model: String,
    pub(super) metadata_key: String,
    pub(super) original_function: Json,
}

// The router services and the executors a batch call reaches, each recording what it was asked.
pub(super) struct Fakes {
    pub(super) deployments: Vec<Deployment>,
    pub(super) credentials: Option<JsonObject>,
    pub(super) failing: BTreeSet<String>,
    pub(super) pages: BTreeMap<String, Json>,
    pub(super) calls: Mutex<Vec<(String, RequestMap)>>,
    pub(super) lookups: Mutex<Vec<String>>,
    pub(super) updates: Mutex<Vec<String>>,
    pub(super) prepared: Mutex<Vec<Prepared>>,
    pub(super) probes: Mutex<Vec<Json>>,
    pub(super) counters: Arc<Mutex<BTreeMap<String, CallCounts>>>,
}

fn deployment(params: &str, info: &str) -> Deployment {
    Deployment {
        model_name: String::from("jobs"),
        litellm_params: serde_json::from_str(params).unwrap(),
        model_info: serde_json::from_str(info).unwrap(),
    }
}

// The deployments every pick and list answers, as (litellm_params, model_info) JSON texts.
pub(super) fn fakes(deployments: &[(&str, &str)], credentials: Option<&str>) -> Fakes {
    Fakes {
        deployments: deployments
            .iter()
            .map(|&(params, info)| deployment(params, info))
            .collect(),
        credentials: credentials.map(|text| serde_json::from_str(text).unwrap()),
        failing: BTreeSet::new(),
        pages: BTreeMap::new(),
        calls: Mutex::default(),
        lookups: Mutex::default(),
        updates: Mutex::default(),
        prepared: Mutex::default(),
        probes: Mutex::default(),
        counters: Arc::default(),
    }
}

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

pub(super) fn request(text: &str) -> RequestMap {
    serde_json::from_str(text).unwrap()
}

#[async_trait]
impl GenericFallbacks for Fakes {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        request.insert(metadata_key.to_owned(), Json::Object(JsonObject::new()));
        let original_function = request
            .get("original_function")
            .cloned()
            .unwrap_or(Json::Null);
        self.prepared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Prepared {
                model: model.to_owned(),
                metadata_key: metadata_key.to_owned(),
                original_function,
            });
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let mut request = run.request;
        request.shift_remove("original_function");
        attempt.call(request).await
    }
}

#[async_trait]
impl Routing for Fakes {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(selection.1.clone());
        self.deployments
            .first()
            .cloned()
            .ok_or_else(|| RouterError::from("no deployment to pick"))
    }
    async fn check(&self, _: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        Ok(())
    }
    async fn select_sync(&self, _: &Selection<'_>) -> Result<Deployment, RouterError> {
        Err(RouterError::from("unexpected sync selection"))
    }
    fn model_names_contains(&self, _: &str) -> bool {
        panic!("model list")
    }
    fn has_model_id(&self, _: &str) -> bool {
        panic!("model id")
    }
    async fn check_sync(&self, _: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        Err(RouterError::from("unexpected sync check"))
    }
    fn blocks(&self, _: &str, _: &Json, _: &RequestMap) -> bool {
        panic!("content policy")
    }
}

impl GenericDeployments for Fakes {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        self.updates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(function_name.to_owned());
        let info = Json::Object(deployment.model_info.clone());
        request.insert(String::from("model_info"), info);
        Ok(())
    }
}

impl GenericProviders for Fakes {
    fn provider(&self, _: &JsonObject) -> Option<String> {
        Some(String::from("inferred"))
    }
}

impl DeploymentClients for Fakes {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        let info = Json::Object(deployment.model_info.clone());
        request.insert(String::from("model_info"), info);
        Ok(())
    }
    fn sync_client(&self, _: &Deployment, _: &RequestMap) -> Json {
        panic!("sync client")
    }
    fn async_client(&self, _: &Deployment, _: &RequestMap) -> Json {
        Json::Text(String::from("cached client"))
    }
    fn slot(
        &self,
        _: &Deployment,
        _: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        Ok(None)
    }
}

#[async_trait]
impl GenericCallExecutor for Fakes {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let GenericRequest {
            call_type, args, ..
        } = request;
        // a vector store create without a model reaches its executor with no deployment model, so it goes under the empty name
        let model = match args.get("model") {
            None => String::new(),
            Some(Json::Text(model)) => model.clone(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => {
                panic!("the deployment model is not a string")
            }
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((call_type, args));
        if self.failing.contains(&model) {
            return Err(GenericError::from(plain_error("provider refused the call")));
        }
        let answer = self.pages.get(&model).cloned();
        Ok(GenericOutcome::Json(
            answer.unwrap_or_else(|| json(r#"{"id":"batch-1"}"#)),
        ))
    }
}

impl ModelDeploymentList for Fakes {
    fn model_list(&self, model_name: Option<&str>) -> Result<Vec<Deployment>, ModelListError> {
        if model_name != Some("jobs") {
            return Err(ModelListError(RouterError::from(
                "the model list asked for another model",
            )));
        }
        Ok(self.deployments.clone())
    }
}

#[async_trait]
impl HealthyDeploymentList for Fakes {
    async fn healthy_deployments(
        &self,
        _: Option<&str>,
        messages: &[Json],
        _: Option<bool>,
        _: &RequestMap,
    ) -> Result<HealthyAnswer, HealthyListError> {
        self.probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Json::List(messages.to_vec()));
        Ok(HealthyAnswer::Many(self.deployments.clone()))
    }
}

impl DeploymentCredentials for Fakes {
    fn credentials_with_provider(&self, model_id: &str) -> Result<Option<JsonObject>, RouterError> {
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model_id.to_owned());
        Ok(self.credentials.clone())
    }
}

// get_llm_provider over a provider/model name: the prefix names the provider unless the deployment declares one.
impl LlmProviderLookup for Fakes {
    fn get_llm_provider(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<ResolvedModel, RouterError> {
        let (prefix, stripped) = model.split_once('/').unwrap_or(("openai", model));
        let provider = custom_llm_provider.unwrap_or(prefix);
        Ok(ResolvedModel {
            model: stripped.to_owned(),
            provider: ProviderIdentity::Custom(provider.to_owned()),
            api_base: None,
            api_key: None,
        })
    }
}

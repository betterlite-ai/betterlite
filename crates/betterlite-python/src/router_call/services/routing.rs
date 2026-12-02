use async_trait::async_trait;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_core::candidates::{deployment_ids, weights, without_blocked};
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::simple_shuffle::pick;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use rand::rng;

const NO_DEPLOYMENT_STATUS: u16 = 429;

// B016's router over the deployments the settings text built: a group picks by simple shuffle.
pub(crate) struct RouterRouting {
    deployments: Vec<DeploymentSpec>,
    cooldown_time: f64,
}

impl RouterRouting {
    pub(crate) fn new(deployments: Vec<DeploymentSpec>, cooldown_time: f64) -> Self {
        Self {
            deployments,
            cooldown_time,
        }
    }

    // The number of deployments one model group serves, which the retry gate reads.
    pub(crate) fn group_len(&self, group: &str) -> usize {
        self.deployments
            .iter()
            .filter(|deployment| deployment.model_name == group)
            .count()
    }

    fn in_group(&self, group: &str) -> Vec<DeploymentSpec> {
        self.deployments
            .iter()
            .filter(|deployment| deployment.model_name == group)
            .cloned()
            .collect()
    }

    fn named(&self, name: &str) -> Option<&DeploymentSpec> {
        self.deployments
            .iter()
            .find(|deployment| deployment.model_name == name || deployment.id() == Some(name))
    }

    fn choose(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        if let Some(specific) = selection.2 {
            return match self.named(specific) {
                Some(found) => Ok(deployment_of(found)),
                None => Err(self.no_deployment(specific)),
            };
        }
        let group = selection.0;
        let candidates = without_blocked(self.in_group(group));
        if candidates.is_empty() {
            return Err(self.no_deployment(group));
        }
        let candidate_weights =
            weights(&candidates).map_err(|error| RouterError::from(error.to_string()))?;
        let mut generator = rng();
        let index = pick(&candidate_weights, &mut generator)
            .map_err(|error| RouterError::from(error.to_string()))?;
        candidates
            .get(index)
            .map(deployment_of)
            .ok_or_else(|| self.no_deployment(group))
    }

    // async_raise_no_deployment_exception's message, on the rate limit class the proxy reads it as.
    fn no_deployment(&self, group: &str) -> RouterError {
        let found = NoDeployment::new(
            group.to_owned(),
            self.cooldown_time,
            false,
            Vec::new(),
            deployment_ids(&self.in_group(group)),
        );
        let context = ErrorContext {
            message: found.message,
            model: Some(group.to_owned()),
            provider: Some(String::new()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        };
        RouterError::from(ErrorClass::RateLimit(Box::new(ResponseDetails::<
            NO_DEPLOYMENT_STATUS,
        >::from(context))))
    }
}

fn deployment_of(spec: &DeploymentSpec) -> Deployment {
    Deployment {
        model_name: spec.model_name.clone(),
        litellm_params: spec.litellm_params.clone(),
        model_info: spec.model_info.clone(),
    }
}

#[async_trait]
impl Routing for RouterRouting {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.choose(selection)
    }

    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.choose(selection)
    }

    fn model_names_contains(&self, model: &str) -> bool {
        self.deployments
            .iter()
            .any(|deployment| deployment.model_name == model)
    }

    fn has_model_id(&self, model: &str) -> bool {
        self.deployments
            .iter()
            .any(|deployment| deployment.id() == Some(model))
    }

    async fn check(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    async fn check_sync(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    fn blocks(&self, _model: &str, _response: &Json, _request: &RequestMap) -> bool {
        false
    }
}

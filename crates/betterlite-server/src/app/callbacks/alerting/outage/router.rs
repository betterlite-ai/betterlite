use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_logging::outage_alerts::ports::{
    OutageApiBase, OutageDeployment, OutageDeployments, OutageProviders, ProviderResolution,
};
use betterlite_models::api_base_lookup::{
    ApiBaseContext, ApiBaseError, ApiBaseHooks, ApiBaseParams, LoginFreeProvider, get_api_base,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_vertex::model_urls::base_url::get_vertex_base_url;
use secrecy::SecretString;
use serde::Deserialize;

use super::error::OutageError;
use crate::router_views::view::RouterView;

// The LiteLLM_Params fields the outage detectors and get_api_base read off a deployment.
#[derive(Deserialize)]
struct DeploymentParams {
    model: String,
    custom_llm_provider: Option<String>,
    region_name: Option<String>,
    vertex_location: Option<String>,
    vertex_project: Option<String>,
    aws_region_name: Option<String>,
    watsonx_region_name: Option<String>,
    api_base: Option<String>,
    base_url: Option<String>,
    api_key: Option<SecretString>,
    stream: Option<bool>,
}

// get_llm_provider and get_api_base read litellm's global alias map, model list and settings; the outage path has none
#[derive(Default)]
struct GlobalInputs {
    aliases: BTreeMap<String, String>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
}

// Router.get_deployment, litellm.get_llm_provider and litellm.get_api_base over the router installed now.
pub struct RouterOutagePorts {
    // None is LiteLLM's llm_router None, where the detectors return before any lookup
    pub view: Option<RouterView>,
    pub catalog: Arc<ModelCatalog>,
}

impl RouterOutagePorts {
    fn params(&self, deployment_id: &str) -> Result<Option<DeploymentParams>, OutageError> {
        let Some(view) = &self.view else {
            return Ok(None);
        };
        let snapshot = view.router.catalog_snapshot();
        let queries = view.router.catalog_queries(&snapshot);
        let Some(deployment) = queries
            .lookup
            .get_deployment(deployment_id)
            .map_err(OutageError::Lookup)?
        else {
            return Ok(None);
        };
        serde_json::to_value(&deployment.litellm_params)
            .and_then(serde_json::from_value)
            .map(Some)
            .map_err(OutageError::Params)
    }

    fn resolution<'context>(
        &'context self,
        inputs: &'context GlobalInputs,
    ) -> ResolutionContext<'context> {
        ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &inputs.known_model_names,
            custom_providers: &inputs.custom_providers,
            environment: &inputs.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }
}

impl OutageDeployments for RouterOutagePorts {
    type Error = OutageError;

    fn deployment(&self, deployment_id: &str) -> Result<Option<OutageDeployment>, Self::Error> {
        Ok(self.params(deployment_id)?.map(|params| OutageDeployment {
            model: params.model,
            custom_llm_provider: params.custom_llm_provider,
            region_name: params.region_name,
            vertex_location: params.vertex_location,
            aws_region_name: params.aws_region_name,
            watsonx_region_name: params.watsonx_region_name,
        }))
    }
}

impl OutageProviders for RouterOutagePorts {
    type Error = OutageError;

    // litellm.get_llm_provider(model=model): the outage path passes the model alone
    fn get_llm_provider(&self, model: &str) -> Result<ProviderResolution, Self::Error> {
        let inputs = GlobalInputs::default();
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        let resolved =
            resolve(&request, &self.resolution(&inputs)).map_err(OutageError::Provider)?;
        Ok(ProviderResolution {
            model: resolved.model,
            provider: resolved.provider.slug().to_owned(),
        })
    }
}

impl OutageApiBase for RouterOutagePorts {
    type Error = OutageError;

    // litellm.get_api_base(model=model, optional_params=deployment.litellm_params)
    fn api_base(&self, model: &str, deployment_id: &str) -> Result<Option<String>, Self::Error> {
        let params = self
            .params(deployment_id)?
            .ok_or_else(|| OutageError::MissingDeployment {
                deployment_id: deployment_id.to_owned(),
            })?;
        let inputs = GlobalInputs::default();
        let resolution = self.resolution(&inputs);
        let context = ApiBaseContext {
            model_alias_map: &inputs.aliases,
            hooks: self,
            resolution: &resolution,
        };
        let lookup = ApiBaseParams {
            api_base: params.api_base,
            base_url: params.base_url,
            custom_llm_provider: params.custom_llm_provider,
            api_key: params.api_key,
            vertex_location: params.vertex_location,
            vertex_project: params.vertex_project,
            stream: params.stream == Some(true),
        };
        get_api_base(model, &lookup, &context).map_err(OutageError::ApiBase)
    }
}

impl ApiBaseHooks for RouterOutagePorts {
    // litellm reads the login-free base from the provider's auth file on disk, which the gateway never reads
    fn login_free_api_base(&self, _provider: LoginFreeProvider) -> Option<String> {
        None
    }

    fn vertex_claude_url(
        &self,
        location: &str,
        project: &str,
        model: &str,
        stream: bool,
    ) -> Result<String, ApiBaseError> {
        let action = if stream {
            "streamRawPredict"
        } else {
            "rawPredict"
        };
        get_vertex_base_url(Some(location))
            .map(|base| {
                format!("{base}/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:{action}")
            })
            .map_err(|error| ApiBaseError::InvalidVertexLocation {
                message: error.to_string(),
            })
    }
}

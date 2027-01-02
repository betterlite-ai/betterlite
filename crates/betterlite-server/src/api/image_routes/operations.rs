use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_config::sections::azure_url_policy::AzureCredentials;
use betterlite_config::sections::bedrock_aws_endpoints::Settings as BedrockEndpoints;
use betterlite_config::sections::image_edit_call::Settings as EditSettings;
use betterlite_config::sections::image_generation_call::Settings;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_core::api::image_generation_call::call::ImageGenerationCall;
use betterlite_core::api::image_generation_call::plan::{
    CatalogIdentity, ImageGenerationPlan, image_generation,
};
use betterlite_core::operation::image_generation::{ImageGenerationResult, ImageRouteFailure};
use betterlite_models::catalog::{CatalogError, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use indexmap::IndexMap;
use secrecy::SecretString;

use self::azure::AzureSetup;
use self::seam::RouteImageOperations;
use super::success::now_seconds;
use super::transport::RecordingClient;
use super::{ImageCalls, error};

pub(super) mod answer;
pub(super) mod azure;
mod bedrock;
pub(super) mod bfl;
mod generic;
pub(crate) use generic::openrouter::generation_defaults;
pub(super) use generic::openrouter::{apply_defaults, deployment_slot, studio_edit_cost};
mod mapper;
mod openai;
pub(super) mod seam;
pub(crate) mod tests;

const BEARER_TOKEN_NAME: &str = "AWS_BEARER_TOKEN_BEDROCK";

// What B998's plan and B999's edit read beside the deployment: the litellm_settings sections, the environment and the live secret reads
pub(crate) struct GenerationSetup {
    settings: Settings,
    pub(super) edit_settings: EditSettings,
    pub(super) environment: BTreeMap<String, String>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    globals: GlobalCredentials,
    pub(super) drop_params: bool,
    // litellm.constants.DEFAULT_MAX_RECURSE_DEPTH, the depth BFL's edit reads a nested image list to
    pub(super) max_recurse_depth: i64,
    pub(super) secrets: LiveSecrets,
    // the model_list entries, whose litellm_params.api_version ChatDeployment does not carry
    model_list: Vec<ModelDeployment>,
    // get_azure_credentials of each model_list entry, in the same order
    azure_credentials: Vec<AzureCredentials>,
    pub(super) azure: AzureSetup,
    pub(super) bedrock_endpoints: BedrockEndpoints,
    pub(super) aws_credentials: AwsCredentialChain,
    // litellm.model_cost as the Bedrock edit selector reads it, parsed from the live map once per reload; an entry that fails to parse answers each Bedrock edit
    pub(super) bedrock_costs: CatalogDerived<Result<Arc<ParamMap>, CatalogError>>,
}

impl GenerationSetup {
    pub(crate) fn new(
        config: &Config,
        environment: BTreeMap<String, String>,
        secrets: LiveSecrets,
        aws_credentials: AwsCredentialChain,
    ) -> Self {
        Self {
            settings: config.sections.image_generation_call.clone(),
            edit_settings: config.sections.image_edit_call.clone(),
            environment,
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            // the proxy registers no custom image handler, so the custom provider set stays empty
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            globals: GlobalCredentials::from(config),
            drop_params: config.sections.drop_params.policy.global_drop_params,
            max_recurse_depth: config.sections.mistral_options.max_recurse_depth,
            secrets,
            model_list: config.model_list.clone(),
            azure_credentials: config.sections.azure_url_policy.deployments.clone(),
            azure: AzureSetup::new(config),
            bedrock_endpoints: config.sections.bedrock_aws_endpoints.clone(),
            aws_credentials,
            bedrock_costs: CatalogDerived::default(),
        }
    }

    // the executor's resolution context, the one CatalogIdentity resolves the deployment's model through
    pub(super) fn context<'setup>(
        &'setup self,
        catalog: &'setup ModelCatalog,
    ) -> ResolutionContext<'setup> {
        ResolutionContext {
            catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        }
    }

    // bedrock_bearer_token: the call's own key first, then the secret named AWS_BEARER_TOKEN_BEDROCK
    pub(super) async fn bedrock_bearer(
        &self,
        own_key: Option<&SecretString>,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        if own_key.is_some() {
            return Ok(None);
        }
        self.secrets.secret_str(BEARER_TOKEN_NAME).await
    }

    // the executor builds one deployment per model_list entry in order, so the picked one's id names its own entry and its Azure credentials
    pub(super) fn entry(
        &self,
        deployments: &[ChatDeployment],
        deployment: &ChatDeployment,
    ) -> Option<(&ModelDeployment, &AzureCredentials)> {
        let index = deployments
            .iter()
            .position(|found| found.model_id == deployment.model_id)?;
        Some((
            self.model_list.get(index)?,
            self.azure_credentials.get(index)?,
        ))
    }
}

// litellm.aimage_generation for the picked deployment: its model, key, base and timeout, and the params the route split
pub(super) async fn generate(
    calls: &ImageCalls,
    deployment: &ChatDeployment,
    prompt: &str,
    optional_params: &IndexMap<String, Json>,
    client: &RecordingClient,
) -> Result<ImageGenerationResult, ImageRouteFailure> {
    let setup = &calls.generation;
    let redactor = &calls.executor.redactor;
    let mut kwargs = optional_params.clone();
    // a null or non-text prompt is kept for the OpenAI arm, whose SDK body sends it as given
    let prompt_override = kwargs.shift_remove("prompt");
    let (entry, _azure) = setup.entry(&calls.executor.deployments, deployment).unzip();
    let call = image_call(deployment, prompt, kwargs, entry)?;
    let snapshot = calls.executor.model_cost.load();
    let context = setup.context(&snapshot.catalog);
    let identity = CatalogIdentity { context: &context };
    let operations = RouteImageOperations {
        client,
        calls,
        entry,
        prompt_override,
        kept: Mutex::new(None),
        picked: Mutex::new(None),
    };
    let plan = ImageGenerationPlan {
        identity: &identity,
        operations: &operations,
        settings: &setup.settings,
        environment: &setup.environment,
        custom_providers: &setup.custom_providers,
        custom_provider_map: &[],
        azure_ad_token_provider: None,
        drop_params: setup.drop_params,
        redactor,
    };
    let mut logging = logging_state(
        redactor,
        "aimage_generation",
        &deployment.litellm_model,
        "",
        &call.kwargs,
    )
    .map_err(|source| error::provider_failure(500, source.to_string()))?;
    let answer = image_generation(&plan, call, &mut logging).await;
    operations.finish(answer)
}

// the declared fields leave the kwargs, since B998 drops every OpenAI parameter name it finds there
fn image_call(
    deployment: &ChatDeployment,
    prompt: &str,
    mut kwargs: IndexMap<String, Json>,
    entry: Option<&ModelDeployment>,
) -> Result<ImageGenerationCall, ImageRouteFailure> {
    let image_count = count(kwargs.shift_remove("n"))?;
    let quality = text(&mut kwargs, "quality")?;
    let response_format = text(&mut kwargs, "response_format")?;
    let size = text(&mut kwargs, "size")?;
    let style = text(&mut kwargs, "style")?;
    let user = text(&mut kwargs, "user")?;
    // the proxy always calls the async entry point
    kwargs.insert(String::from("aimg_generation"), Json::Bool(true));
    if let Some(organization) = &deployment.organization {
        kwargs.insert(
            String::from("organization"),
            Json::Text(organization.clone()),
        );
    }
    Ok(ImageGenerationCall {
        model: Some(deployment.litellm_model.clone()),
        prompt: prompt.to_owned(),
        image_count,
        quality,
        response_format,
        size,
        style,
        user,
        timeout: deployment.timeout_seconds,
        api_key: deployment.api_key.clone(),
        api_base: (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone()),
        api_version: entry.and_then(|found| found.litellm_params.api_version.clone()),
        custom_llm_provider: None,
        client_kind: None,
        now_seconds: now_seconds(),
        kwargs,
    })
}

pub(super) fn count(value: Option<Json>) -> Result<Option<i64>, ImageRouteFailure> {
    let number = match value {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::Number(number)) => number.as_i64(),
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => None,
    };
    // image_generation types n as an int, so any other value is refused instead of dropped
    number
        .map(Some)
        .ok_or_else(|| error::provider_failure(400, String::from("n must be an integer")))
}

pub(super) fn text(
    kwargs: &mut IndexMap<String, Json>,
    name: &str,
) -> Result<Option<String>, ImageRouteFailure> {
    match kwargs.shift_remove(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(value)) => Ok(Some(value)),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => Err(
            error::provider_failure(400, format!("{name} must be a string")),
        ),
    }
}

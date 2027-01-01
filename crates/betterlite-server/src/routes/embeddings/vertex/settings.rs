use std::{ptr, sync::Arc};

use crate::state::ServerState;
use betterlite_config::loader::parse_deployment;
use betterlite_config::sections::deployment_request_params::{
    EmbeddingDefaults, Raw as RawDefaults,
};
use betterlite_config::sections::{
    Section as _, azure_credentials, bedrock_settings, mock_response::MockResponse,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;

use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::server::chat_setup::legacy_providers::Configured;
use crate::server::chat_setup::provider_call::embedding::RowSource;
use crate::server::chat_setup::provider_call::embedding::credentials::Credentials;

pub(in crate::routes::embeddings) struct Settings {
    pub verify: Option<bool>,
    pub configured: Configured,
    pub mock: Option<MockResponse>,
    pub credentials: Credentials,
    pub defaults: EmbeddingDefaults,
    pub row: RowSource,
}
pub(in crate::routes::embeddings) fn startup_settings(
    server: &ServerState,
    row: &ChatDeployment,
) -> Option<Settings> {
    let is_selected = |candidate: &ChatDeployment| ptr::addr_eq(candidate, row);
    let index = server.executor.deployments.iter().position(is_selected)?;
    let (config, sections) = (&server.config, &server.config.sections);
    let (aws, azure) = (&sections.bedrock_settings, &sections.azure_credentials);
    let defaults = sections.deployment_request_params.embeddings.get(index)?;
    let params = &config.model_list.get(index)?.litellm_params;
    Some(Settings {
        verify: params.ssl_verify,
        configured: Configured::from(params),
        mock: sections.mock_response.deployments.get(index)?.clone(),
        credentials: Credentials::at(index, aws, azure, params.api_base.clone())?,
        defaults: defaults.clone(),
        row: RowSource::startup(config, index)?,
    })
}
type Resolved = Result<(ChatDeployment, Settings), RowError>;
pub(in crate::routes::embeddings) fn resolve(server: &ServerState, spec: &Spec) -> Resolved {
    let params = &spec.litellm_params;
    let encoded = serde_json::to_string(&spec.to_json())?;
    let azure_api = Arc::clone(&server.azure_runtime.composition);
    let costs = Arc::clone(&server.executor.model_cost);
    let mut env = server.shared.environment.clone();
    // RowInputs inherits ConfigLoader's normalized policy through OpenAiDefaults.
    env.remove("LITELLM_DROP_PARAMS");
    let inputs = RowInputs::new(&server.config, env, costs, azure_api);
    let lookup = &inputs.environment;
    let entry = parse_deployment(&encoded, lookup)?;
    let deployment = inputs.resolve(&entry, params)?;
    // The caller can still select a mock after routing, even for a provider without a live adapter.
    let document = format!(r#"{{"model_list":[{encoded}]}}"#);
    let aws = serde_json::from_str::<bedrock_settings::Raw>(&document)?.convert(lookup)?;
    let mut azure = serde_json::from_str::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let (raw, _) = RawDefaults::parse(&document)?;
    let mut converted = raw.convert(lookup)?;
    let base = entry.litellm_params.api_base.clone();
    let credentials = Credentials::at(0, &aws, &azure, base).unwrap_or_default();
    let row = RowSource {
        params: converted.deployments.pop().unwrap_or_default(),
        api_version: entry.litellm_params.api_version.clone(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
        client: RowSource::client_options(params),
    };
    let settings = Settings {
        verify: entry.litellm_params.ssl_verify,
        configured: Configured::from(&entry.litellm_params),
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        credentials,
        defaults: converted.embeddings.pop().unwrap_or_default(),
        row,
    };
    Ok((deployment, settings))
}

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::{mantle_inputs::records::MantleGlobals, signing::target::RegionInputs};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::{
    bedrock_aws_endpoints, bedrock_converse_messages, bedrock_invoke_request,
    bedrock_legacy_models, bedrock_mantle_inputs, bedrock_settings, claude_platform_inputs,
};
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_prompts::bedrock_images::remote::RemoteImage;

use super::{Completion, Globals, gateway::rejected};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use betterlite_anthropic::stream_state::state;
use betterlite_bedrock::invoke_primitives::config::Params;
use betterlite_bedrock::{
    agentcore_stream, invoke_events::DecoderClock, request_policy::BedrockRequestPolicy,
};
use betterlite_config::sections::drop_params;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use secrecy::{ExposeSecret, SecretString};
use serde_json::value::to_raw_value;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::time::SystemTime;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct Sources {
    pub clock: DecoderClock,
    pub now: fn() -> SystemTime,
}

impl agentcore_stream::IdSource for Sources {
    fn next_id(&self) -> Uuid {
        (self.clock.next_id)()
    }
}
impl state::IdSource for Sources {
    fn next_id(&self) -> Uuid {
        (self.clock.next_id)()
    }
}

// Lengths separate adjacent values even when a credential contains a field name.
#[must_use]
#[rustfmt::skip]
pub fn deployment_id(model_id: &str, settings: Option<&AwsSettings>, platform: Option<&claude_platform_inputs::PlatformInputs>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(model_id.as_bytes());
    if let Some(aws) = settings { hash_aws_fields(&mut hasher, aws); }
    if let Some(inputs) = platform { hash_platform_fields(&mut hasher, inputs); }
    hex::encode(hasher.finalize())
}

#[rustfmt::skip]
fn hash_aws_fields(hasher: &mut Sha256, aws: &AwsSettings) {
    let tags = aws.session_tags.as_ref().and_then(|value| serde_json::to_string(value).ok());
    hash_fields(hasher, &[
        aws.access_key_id.as_ref().map(ExposeSecret::expose_secret), aws.secret_access_key.as_ref().map(ExposeSecret::expose_secret),
        aws.session_token.as_ref().map(ExposeSecret::expose_secret), aws.region_name.as_deref(), aws.session_name.as_deref(),
        aws.profile_name.as_deref(), aws.role_name.as_deref(), aws.web_identity_token.as_ref().map(ExposeSecret::expose_secret),
        aws.sts_endpoint.as_deref(), aws.external_id.as_deref(), tags.as_deref(), aws.role_arn.as_deref(),
        aws.web_identity_token_file.as_deref(), aws.bearer_token.as_ref().map(ExposeSecret::expose_secret),
    ]);
}

#[rustfmt::skip]
fn hash_platform_fields(hasher: &mut Sha256, inputs: &claude_platform_inputs::PlatformInputs) {
    hash_fields(hasher, &[
        inputs.workspace_id.as_deref(), inputs.aws_workspace_id.as_deref(),
        inputs.anthropic_hyphen_workspace_id.as_deref(), inputs.anthropic_workspace_id.as_deref(),
    ]);
}

#[rustfmt::skip]
fn hash_fields(hasher: &mut Sha256, fields: &[Option<&str>]) {
    for field in fields {
        match field {
            None => hasher.update([0_u8]),
            Some(text) => { hasher.update([1_u8]); hasher.update(text.len().to_be_bytes()); hasher.update(text.as_bytes()); }
        }
    }
}

pub struct BedrockRuntime {
    pub environment: BTreeMap<String, String>,
    pub catalog: CatalogCapabilities,
    pub sources: Sources,
    pub policy: Option<BedrockRequestPolicy>,
    pub drops: drop_params::Settings,
    pub ids: Vec<String>,
    pub settings: bedrock_settings::Settings,
    pub endpoints: bedrock_aws_endpoints::Settings,
    pub legacy: bedrock_legacy_models::Settings,
    pub invoke: bedrock_invoke_request::Settings,
    pub converse: bedrock_converse_messages::Settings,
    pub platform: claude_platform_inputs::Settings,
    pub credentials: AwsCredentialChain,
    pub remote: RemoteImage<SystemResolver>,
    pub globals: Globals,
}

#[must_use]
pub fn identity(ids: &[String], model_id: Option<&str>) -> Option<usize> {
    let id = model_id?;
    let mut matching = ids.iter().enumerate().filter(|(_, key)| key.as_str() == id);
    let (index, _) = matching.next()?;
    matching.next().is_none().then_some(index)
}

#[must_use]
pub fn user_urls(config: &Config) -> UserUrlFetcher<SystemResolver> {
    let policy = &config.sections.user_url_policy;
    let validator = UrlValidator::new(
        SystemResolver,
        &policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    UserUrlFetcher {
        validator,
        validation: policy.user_url_validation,
    }
}

// the call's AWS names: what the credentials stage read when it ran, else the load-time section copy every caller without the stage keeps
#[derive(Clone, Copy)]
pub(super) struct CallValues<'aws> {
    pub(super) region_name: Option<&'aws str>,
    pub(super) region: Option<&'aws str>,
    pub(super) session_region: Option<&'aws str>,
    pub(super) runtime_endpoint: Option<&'aws str>,
    pub(super) bearer: Option<&'aws SecretString>,
}

pub(super) fn call_values<'aws>(
    runtime: &'aws BedrockRuntime,
    settings: &'aws AwsSettings,
    deployment: &'aws Deployment,
) -> CallValues<'aws> {
    let endpoints = &runtime.endpoints;
    let session_region = endpoints.session_region.as_deref();
    let loaded = CallValues {
        region_name: endpoints.aws_region_name.as_deref(),
        region: endpoints.aws_region.as_deref(),
        session_region,
        runtime_endpoint: endpoints.aws_bedrock_runtime_endpoint.as_deref(),
        bearer: settings.bearer_token.as_ref(),
    };
    deployment
        .aws_environment
        .as_ref()
        .map_or(loaded, |read| CallValues {
            region_name: read.region_name.as_deref(),
            region: read.region.as_deref(),
            session_region,
            runtime_endpoint: read.runtime_endpoint.as_deref(),
            bearer: read.bearer_token.as_ref(),
        })
}

// The router already merged the caller's kwargs over the row, so the attempt's keys replace the startup row's.
pub(super) fn signing_settings(settings: &AwsSettings, deployment: &Deployment) -> AwsSettings {
    let mut signing = settings.clone();
    let staged = deployment.aws_environment.as_ref();
    if let Some(keys) = staged.and_then(|read| read.attempt_keys.as_ref()) {
        signing.access_key_id.clone_from(&keys.access_key_id);
        signing
            .secret_access_key
            .clone_from(&keys.secret_access_key);
        signing.session_token.clone_from(&keys.session_token);
    }
    signing
}

// the deployment's own region in AwsSettings ranks before the call's AWS_REGION_NAME, as _get_aws_region_name checks it first
pub(super) fn regions<'aws>(
    settings: &'aws AwsSettings,
    values: CallValues<'aws>,
) -> RegionInputs<'aws> {
    RegionInputs {
        environment_region_name: settings.region_name.as_deref().or(values.region_name),
        environment_region: values.region,
        session_region: values.session_region,
    }
}

#[must_use]
pub fn mantle_globals(
    settings: &bedrock_mantle_inputs::Settings,
    regions: RegionInputs<'_>,
) -> MantleGlobals {
    MantleGlobals {
        aws_region_name: regions.environment_region_name.map(str::to_owned),
        aws_region: regions.environment_region.map(str::to_owned),
        mantle_api_base: settings.api_base.clone(),
        mantle_region: settings.region.clone(),
        mantle_api_key: settings.api_key.clone(),
        aws_bearer_token: settings.aws_bearer_token.clone(),
    }
}

#[rustfmt::skip]
pub(super) fn signing_options( call: &Completion, settings: &AwsSettings, ) -> Result<Params, OperationError> {
    let mut options = Params::new();
    if let Some(region) = &settings.region_name {
        options.insert(
            "aws_region_name".to_owned(),
            to_raw_value(region).map_err(rejected)?,
        );
    }
    if let Some(id) = call.optional.get("model_id") {
        options.insert("model_id".to_owned(), to_raw_value(id).map_err(rejected)?);
    }
    Ok(options)
}

#[must_use]
pub fn metadata_policy(fields: &[String]) -> Option<BedrockRequestPolicy> {
    if fields.is_empty() {
        return None;
    }
    Some(BedrockRequestPolicy {
        fields: fields.iter().cloned().collect(),
    })
}

#[must_use]
pub fn chat_settings(
    config: &Config,
    deployments: &[ChatDeployment],
) -> bedrock_settings::Settings {
    let mut settings = config.sections.bedrock_settings.clone();
    for (index, (aws, chat)) in settings.deployments.iter_mut().zip(deployments).enumerate() {
        apply_region_source(config, index, chat, aws);
    }
    settings
}

// Explicit and inherited regions can be identical strings but route to different Mantle hosts.
#[must_use]
pub fn chat_deployment_id(config: &Config, index: usize, chat: &ChatDeployment) -> String {
    let sections = &config.sections;
    let mut aws = sections.bedrock_settings.deployments.get(index).cloned();
    if let Some(settings) = &mut aws {
        apply_region_source(config, index, chat, settings);
    }
    let platform = sections.claude_platform_inputs.deployments.get(index);
    deployment_id(&chat.model_id, aws.as_ref(), platform)
}

// AWS settings already include AWS_REGION_NAME, which ranks below a Mantle model prefix and BEDROCK_MANTLE_REGION.
fn apply_region_source(
    config: &Config,
    index: usize,
    chat: &ChatDeployment,
    aws: &mut AwsSettings,
) {
    if Provider::slug(chat) != "bedrock_mantle" {
        return;
    }
    let Some(ConfigValue::List(rows)) = config.document.values.get("model_list") else {
        return;
    };
    let Some(ConfigValue::Object(row)) = rows.get(index) else {
        return;
    };
    let Some(ConfigValue::Object(params)) = row.get("litellm_params") else {
        return;
    };
    if matches!(
        params.get("aws_region_name"),
        None | Some(ConfigValue::Null)
    ) {
        aws.region_name = None;
    }
}

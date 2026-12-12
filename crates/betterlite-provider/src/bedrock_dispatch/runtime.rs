use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::{mantle_inputs::records::MantleGlobals, signing::target::RegionInputs};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::{
    bedrock_aws_endpoints, bedrock_converse_messages, bedrock_invoke_request,
    bedrock_legacy_models, bedrock_settings, claude_platform_inputs,
};
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_prompts::bedrock_images::remote::RemoteImage;

use super::{Completion, Globals, gateway::rejected};
use crate::operation::OperationError;
use betterlite_anthropic::stream_state::state;
use betterlite_bedrock::invoke_primitives::config::Params;
use betterlite_bedrock::{
    agentcore_stream, invoke_events::DecoderClock, request_policy::BedrockRequestPolicy,
};
use betterlite_config::sections::drop_params;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use secrecy::ExposeSecret as _;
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

// generate_model_id over the deployment's own id and every configured AWS setting: reordering the model list keeps
// each id, and two entries that differ only in their AWS account stay apart.
#[must_use]
pub fn deployment_id(model_id: &str, settings: Option<&AwsSettings>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(model_id.as_bytes());
    if let Some(settings) = settings {
        for (name, value) in aws_values(settings) {
            hasher.update(name.as_bytes());
            hasher.update(value.as_bytes());
        }
    }
    hex::encode(hasher.finalize())
}

fn aws_values(settings: &AwsSettings) -> Vec<(&'static str, String)> {
    let pairs = [
        (
            "aws_access_key_id",
            settings
                .access_key_id
                .as_ref()
                .map(|value| value.expose_secret().clone()),
        ),
        (
            "aws_secret_access_key",
            settings
                .secret_access_key
                .as_ref()
                .map(|value| value.expose_secret().clone()),
        ),
        (
            "aws_session_token",
            settings
                .session_token
                .as_ref()
                .map(|value| value.expose_secret().clone()),
        ),
        ("aws_region_name", settings.region_name.clone()),
        ("aws_session_name", settings.session_name.clone()),
        ("aws_profile_name", settings.profile_name.clone()),
        ("aws_role_name", settings.role_name.clone()),
        (
            "aws_web_identity_token",
            settings
                .web_identity_token
                .as_ref()
                .map(|value| value.expose_secret().clone()),
        ),
        ("aws_sts_endpoint", settings.sts_endpoint.clone()),
        ("aws_external_id", settings.external_id.clone()),
        (
            "aws_session_tags",
            settings
                .session_tags
                .as_ref()
                .and_then(|value| serde_json::to_string(value).ok()),
        ),
        ("aws_role_arn", settings.role_arn.clone()),
        (
            "aws_web_identity_token_file",
            settings.web_identity_token_file.clone(),
        ),
        (
            "aws_bearer_token",
            settings
                .bearer_token
                .as_ref()
                .map(|value| value.expose_secret().clone()),
        ),
    ];
    pairs
        .into_iter()
        .filter_map(|(name, value)| Some((name, value?)))
        .collect()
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
    ids.iter().position(|key| key == id)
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

pub(super) fn regions<'aws>(
    runtime: &'aws BedrockRuntime,
    settings: &'aws AwsSettings,
) -> RegionInputs<'aws> {
    let endpoints = &runtime.endpoints;
    RegionInputs {
        environment_region_name: settings
            .region_name
            .as_deref()
            .or(endpoints.aws_region_name.as_deref()),
        environment_region: endpoints.aws_region.as_deref(),
        session_region: endpoints.session_region.as_deref(),
    }
}

pub(super) fn mantle_globals(runtime: &BedrockRuntime, regions: RegionInputs<'_>) -> MantleGlobals {
    let settings = &runtime.globals.mantle;
    MantleGlobals {
        aws_region_name: regions.environment_region_name.map(str::to_owned),
        aws_region: regions.environment_region.map(str::to_owned),
        mantle_api_base: settings.api_base.clone(),
        mantle_region: settings.region.clone(),
        mantle_api_key: settings.api_key.clone(),
        aws_bearer_token: settings.aws_bearer_token.clone(),
    }
}

pub(super) fn signing_options(
    call: &Completion,
    settings: &AwsSettings,
) -> Result<Params, OperationError> {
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

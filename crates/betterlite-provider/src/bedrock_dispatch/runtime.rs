use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::{
    bedrock_aws_endpoints, bedrock_converse_messages, bedrock_invoke_request,
    bedrock_legacy_models, bedrock_settings, claude_platform_inputs,
};
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_prompts::bedrock_images::remote::RemoteImage;

use super::Globals;

pub struct BedrockRuntime {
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
    let mut found = ids.iter().enumerate().filter(|(_, key)| key.as_str() == id);
    let (index, _key) = found.next()?;
    found.next().is_none().then_some(index)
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

use betterlite_config::sections::batch_provider_cancel::Settings;
use secrecy::SecretString;
use serde::Deserialize;

use crate::api::resource_sdk_settings::timeout::{
    FineTuningTimeout, StructuredTimeout, TimeoutError, TimeoutValue, request_timeout,
    resolve_fine_tuning_timeout,
};
use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};

use super::CancelBatchCall;

// the kwargs cancel_batch reads through GenericLiteLLMParams and get_litellm_params
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CancelParams {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub api_version: Option<String>,
    pub organization: Option<String>,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
    pub vertex_credentials: Option<SecretString>,
    pub azure_ad_token: Option<SecretString>,
    pub aws_region_name: Option<String>,
    pub aws_access_key_id: Option<String>,
    pub aws_secret_access_key: Option<SecretString>,
    pub aws_session_token: Option<SecretString>,
    pub timeout: Option<CancelTimeout>,
    pub request_timeout: Option<f64>,
    pub max_retries: Option<i64>,
}

// GenericLiteLLMParams.timeout declares float | str | httpx.Timeout
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum CancelTimeout {
    Plain(TimeoutValue),
    Structured(StructuredTimeout),
}

impl From<&Settings> for ResourceSdkSettings {
    fn from(settings: &Settings) -> Self {
        Self::from(settings.clone())
    }
}

impl From<&CancelParams> for ResourceSdkRequestOptions {
    fn from(params: &CancelParams) -> Self {
        Self {
            api_base: params.api_base.clone(),
            api_version: params.api_version.clone(),
            api_key: params.api_key.clone(),
            organization: params.organization.clone(),
            vertex_project: params.vertex_project.clone(),
            vertex_location: params.vertex_location.clone(),
            vertex_credentials: params.vertex_credentials.clone(),
        }
    }
}

pub fn resolve_timeout(call: &CancelBatchCall) -> Result<FineTuningTimeout, TimeoutError> {
    let provider = call.provider.0.as_str();
    match configured(call.params.timeout.as_ref()) {
        Configured::Structured(timeout) => {
            resolve_fine_tuning_timeout(None, provider, Some(timeout))
        }
        Configured::Plain(value) => resolve_fine_tuning_timeout(Some(value), provider, None),
        // optional_params.timeout or request_timeout or 600, where a zero or an empty value falls through
        Configured::Unset => Ok(FineTuningTimeout::Seconds(request_timeout(
            None,
            call.params.request_timeout,
        )?)),
    }
}

enum Configured<'value> {
    Unset,
    Plain(&'value TimeoutValue),
    Structured(StructuredTimeout),
}

fn configured(timeout: Option<&CancelTimeout>) -> Configured<'_> {
    match timeout {
        Some(CancelTimeout::Structured(structured)) => Configured::Structured(*structured),
        Some(CancelTimeout::Plain(value @ TimeoutValue::Number(seconds)))
            if *seconds != 0.0_f64 =>
        {
            Configured::Plain(value)
        }
        Some(CancelTimeout::Plain(value @ TimeoutValue::String(text))) if !text.is_empty() => {
            Configured::Plain(value)
        }
        None | Some(CancelTimeout::Plain(_)) => Configured::Unset,
    }
}

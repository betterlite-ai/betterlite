use betterlite_config::sections::guardrail_identity::item::{GuardrailFlag, GuardrailValue};
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::HookInitError;
use super::{ParamMap, read, required_name};

mod tests;

const VENDOR: &str = "Microsoft Agent 365";
const TENANT_ID_ENV: &str = "AGENT365_TENANT_ID";
const CLIENT_ID_ENV: &str = "AGENT365_CLIENT_ID";
const CLIENT_SECRET_ENV: &str = "AGENT365_CLIENT_SECRET";
const DEFAULT_REQUEST_TIMEOUT: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoredOverride {
    ApiBase,
    ResourceAppId,
    AgentId,
}

impl IgnoredOverride {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::ApiBase => "api_base",
            Self::ResourceAppId => "resource_app_id",
            Self::AgentId => "agent_id",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Agent365Args {
    pub guardrail_name: String,
    pub tenant_id: String,
    pub client_id: String,
    pub client_secret: SecretString,
    pub request_timeout: f64,
    pub unreachable_fallback: UnreachableFallback,
    pub event_hook: LitellmParamsMode,
    pub default_on: GuardrailFlag,
}

pub async fn initialize_agent_365(
    params: &LitellmParams,
    guardrail_name: Option<&str>,
    secrets: &LiveSecrets,
) -> Result<(Agent365Args, Vec<IgnoredOverride>), HookInitError> {
    let (tenant_id, client_id, client_secret) = credentials(params, secrets).await?;
    let name = required_name(guardrail_name, VENDOR)?;
    let args = Agent365Args {
        guardrail_name: name,
        tenant_id,
        client_id,
        client_secret,
        request_timeout: params
            .base
            .fields
            .timeout
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT),
        unreachable_fallback: params.base.fields.unreachable_fallback,
        event_hook: params.mode.clone(),
        default_on: params.base.fields.default_on.unwrap_or_default(),
    };
    Ok((args, ignored_overrides(params)))
}

fn ignored_overrides(params: &LitellmParams) -> Vec<IgnoredOverride> {
    let extra = &params.base.extra.0;
    let mut overrides = Vec::new();
    if params.base.fields.api_base.is_some() {
        overrides.push(IgnoredOverride::ApiBase);
    }
    if extra
        .get("resource_app_id")
        .is_some_and(|value| *value != GuardrailValue::Null)
    {
        overrides.push(IgnoredOverride::ResourceAppId);
    }
    if extra
        .get("agent_id")
        .is_some_and(|value| *value != GuardrailValue::Null)
    {
        overrides.push(IgnoredOverride::AgentId);
    }
    overrides
}

// LiteLLM reads all three names before its first required check
async fn credentials(
    params: &LitellmParams,
    secrets: &LiveSecrets,
) -> Result<(String, String, SecretString), HookInitError> {
    let extra = &params.base.extra.0;
    let tenant_id = text_or_secret(extra, "tenant_id", secrets, TENANT_ID_ENV).await?;
    let client_id = text_or_secret(extra, "client_id", secrets, CLIENT_ID_ENV).await?;
    let configured_secret = read::<String>(extra, VENDOR, "client_secret")?
        .filter(|value| !value.is_empty())
        .map(SecretString::from)
        .or_else(|| {
            params
                .base
                .fields
                .api_key
                .clone()
                .filter(|key| !key.expose_secret().is_empty())
        });
    let client_secret = match configured_secret {
        Some(secret) => Some(secret),
        None => secrets.secret_str(CLIENT_SECRET_ENV).await?,
    };
    let tenant = tenant_id.ok_or(HookInitError::Required {
        vendor: VENDOR,
        setting: "tenant_id",
    })?;
    let client = client_id.ok_or(HookInitError::Required {
        vendor: VENDOR,
        setting: "client_id",
    })?;
    let secret = client_secret.ok_or(HookInitError::Agent365ClientSecretRequired)?;
    Ok((tenant, client, secret))
}

async fn text_or_secret(
    map: &ParamMap,
    key: &str,
    secrets: &LiveSecrets,
    env: &str,
) -> Result<Option<String>, HookInitError> {
    if let Some(value) = read::<String>(map, VENDOR, key)?.filter(|value| !value.is_empty()) {
        return Ok(Some(value));
    }
    let secret = secrets.secret_str(env).await?;
    Ok(secret.map(|value| value.expose_secret().to_owned()))
}

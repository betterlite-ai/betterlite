use std::collections::BTreeMap;

use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings, OAUTH_TOKEN_PREFIX};
use betterlite_core::messages_host_binding::live::{AnthropicReads, anthropic_settings};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret as _, SecretString};

use crate::anthropic_dispatch::base::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, BASE_URL_VARIABLE, Environment, Globals, Surface,
    resolve_base,
};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::read_failure;

const DISABLE_SUFFIX_VARIABLE: &str = "LITELLM_ANTHROPIC_DISABLE_URL_SUFFIX";
const FALLBACK_VARIABLES: &str = "ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN";
const AUTHORIZATION: &str = "authorization";

// what _complete_anthropic read for one call, and the settings copy its handler's validate_environment reads
pub(crate) struct CallCredentials {
    pub(crate) environment: Environment,
    pub(crate) disable_suffix: bool,
    pub(crate) settings: AnthropicSettings,
}

// main.py's reads for one call, each name only where its `or` chain reaches it, and the suffix flag every time
pub(crate) async fn environment(
    runtime: &AnthropicRuntime,
    deployment: &Deployment,
    headers: &BTreeMap<String, SecretString>,
) -> Result<CallCredentials, OperationError> {
    let secrets = &runtime.secrets;
    let globals = &runtime.bases.globals;
    // os.environ.get is reached only past an empty call key, litellm.anthropic_key and litellm.api_key
    let configured = [
        deployment.api_key.as_ref(),
        globals.anthropic_key.as_ref(),
        globals.api_key.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|key| !key.expose_secret().is_empty());
    let api_key = if configured {
        None
    } else {
        environment_key(secrets).await
    };
    let (api_base, base_url) = bases(secrets, deployment, globals).await?;
    let disable_suffix = suffix_disabled(secrets).await?;
    let mut environment = Environment {
        api_base: api_base.map(|base| base.expose_secret().to_owned()),
        base_url: base_url.map(|base| base.expose_secret().to_owned()),
        api_key,
    };
    let base = resolve_base(
        Surface::Messages,
        Some(&deployment.api_base),
        globals,
        &environment,
        disable_suffix,
    );
    let settings =
        handler_settings(runtime, headers, configured, &mut environment, base.url).await?;
    Ok(CallCredentials {
        environment,
        disable_suffix,
        settings,
    })
}

// validate_environment's `api_key or get_secret_str("ANTHROPIC_API_KEY")`, then ANTHROPIC_AUTH_TOKEN
async fn handler_settings(
    runtime: &AnthropicRuntime,
    headers: &BTreeMap<String, SecretString>,
    configured: bool,
    environment: &mut Environment,
    api_base: String,
) -> Result<AnthropicSettings, OperationError> {
    let keyed = configured
        || environment
            .api_key
            .as_ref()
            .is_some_and(|key| !key.expose_secret().is_empty());
    let mut settings = AnthropicSettings {
        api_key: None,
        auth_token: None,
        api_base,
        use_bearer_for_custom_base: runtime.bases.use_bearer_for_custom_base,
        anthropic_version: ANTHROPIC_VERSION.to_owned(),
    };
    if keyed || oauth_bearer(headers) {
        return Ok(settings);
    }
    let reads = AnthropicReads {
        key: true,
        base: false,
    };
    let fallback = anthropic_settings(&runtime.secrets, reads)
        .await
        .map_err(|source| {
            read_failure(SecretTextError::Lookup {
                name: FALLBACK_VARIABLES.to_owned(),
                source,
            })
        })?;
    // an empty stage-one key would beat the settings in the handler, where LiteLLM's `or` passes it over
    environment.api_key = None;
    settings.api_key = fallback.api_key;
    settings.auth_token = fallback.auth_token;
    Ok(settings)
}

// optionally_handle_anthropic_oauth takes a caller's OAuth bearer before get_api_key reads anything
fn oauth_bearer(headers: &BTreeMap<String, SecretString>) -> bool {
    let oauth = format!("Bearer {OAUTH_TOKEN_PREFIX}");
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(AUTHORIZATION))
        .is_some_and(|(_, value)| value.expose_secret().starts_with(&oauth))
}

// LiteLLM's OAuth check and its handler read the first authorization in any casing, and the outbound map keeps one value per name
pub(crate) fn caller_headers(entries: HeaderEntries) -> Headers {
    let mut headers = Headers::new();
    for (name, value) in entries {
        let repeated = name.eq_ignore_ascii_case(AUTHORIZATION)
            && headers
                .keys()
                .any(|known| known.eq_ignore_ascii_case(AUTHORIZATION));
        if !repeated {
            headers.insert(name, value);
        }
    }
    headers
}

async fn suffix_disabled(secrets: &LiveSecrets) -> Result<bool, OperationError> {
    let flag = secrets
        .secret_bool(DISABLE_SUFFIX_VARIABLE)
        .await
        .map_err(|source| {
            read_failure(SecretTextError::Lookup {
                name: DISABLE_SUFFIX_VARIABLE.to_owned(),
                source,
            })
        })?;
    Ok(flag == Some(true))
}

async fn environment_key(secrets: &LiveSecrets) -> Option<SecretString> {
    // the value is cloned out under the lock, so the guard is gone before the next await
    let value = secrets
        .environment
        .lock()
        .await
        .get(API_KEY_VARIABLE)
        .cloned();
    value.map(SecretString::from)
}

// get_secret into a str slot past the call base and litellm.api_base, so a boolean answer is an error naming the variable
async fn bases(
    secrets: &LiveSecrets,
    deployment: &Deployment,
    globals: &Globals,
) -> Result<(Option<SecretString>, Option<SecretString>), OperationError> {
    let based = [
        Some(deployment.api_base.as_str()),
        globals.api_base.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|base| !base.is_empty());
    if based {
        return Ok((None, None));
    }
    let api_base = secrets
        .secret_text(API_BASE_VARIABLE)
        .await
        .map_err(read_failure)?;
    if api_base.is_some() {
        return Ok((api_base, None));
    }
    let base_url = secrets
        .secret_text(BASE_URL_VARIABLE)
        .await
        .map_err(read_failure)?;
    Ok((None, base_url))
}

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret as _, SecretString};

use crate::anthropic_dispatch::base::{
    API_BASE_VARIABLE, API_KEY_VARIABLE, BASE_URL_VARIABLE, Environment, Globals,
};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::read_failure;

const DISABLE_SUFFIX_VARIABLE: &str = "LITELLM_ANTHROPIC_DISABLE_URL_SUFFIX";

// what _complete_anthropic read for one call before its handler runs
pub(crate) struct CallCredentials {
    pub(crate) environment: Environment,
    pub(crate) disable_suffix: bool,
}

// main.py's reads for one call, each name only where its `or` chain reaches it, and the suffix flag every time
pub(crate) async fn environment(
    runtime: &AnthropicRuntime,
    deployment: &Deployment,
) -> Result<CallCredentials, OperationError> {
    let secrets = &runtime.secrets;
    let globals = &runtime.bases.globals;
    let api_key = environment_key(secrets, deployment, globals).await;
    let (api_base, base_url) = bases(secrets, deployment, globals).await?;
    let disable_suffix = secrets
        .secret_bool(DISABLE_SUFFIX_VARIABLE)
        .await
        .map_err(|source| {
            read_failure(SecretTextError::Lookup {
                name: DISABLE_SUFFIX_VARIABLE.to_owned(),
                source,
            })
        })?;
    Ok(CallCredentials {
        environment: Environment {
            api_base: api_base.map(|base| base.expose_secret().to_owned()),
            base_url: base_url.map(|base| base.expose_secret().to_owned()),
            api_key,
        },
        disable_suffix: disable_suffix == Some(true),
    })
}

// os.environ.get, never the manager, and only past an empty call key, litellm.anthropic_key and litellm.api_key
async fn environment_key(
    secrets: &LiveSecrets,
    deployment: &Deployment,
    globals: &Globals,
) -> Option<SecretString> {
    let keyed = [
        deployment.api_key.as_ref(),
        globals.anthropic_key.as_ref(),
        globals.api_key.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|key| !key.expose_secret().is_empty());
    if keyed {
        return None;
    }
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

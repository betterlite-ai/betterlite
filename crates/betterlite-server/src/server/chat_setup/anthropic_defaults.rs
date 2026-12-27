use betterlite_config::sections::anthropic_credentials::Settings as Credentials;
use betterlite_config::types::ModelDeployment;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::anthropic_dispatch::base::{Environment, Surface, resolve_base};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicBases;
use url::Url;

use crate::server::error::ChatSetupError;

// _complete_anthropic calls the base of the Anthropic chain, so the endpoint comes from it and not from resolve_with
pub(super) fn apply_anthropic_defaults(
    resolved: &mut ChatDeployment,
    deployment: &ModelDeployment,
    bases: &AnthropicBases,
    credentials: &Credentials,
    surface: Surface,
) -> Result<(), ChatSetupError> {
    let configured = deployment.litellm_params.api_base.as_deref();
    // the startup endpoint reads the load-time section; each call reads the live names again
    let environment = Environment {
        api_base: Some(credentials.api_base.clone()),
        base_url: None,
        api_key: None,
    };
    let base = resolve_base(
        surface,
        configured,
        &bases.globals,
        &environment,
        credentials.disable_url_suffix,
    );
    resolved.endpoint = Url::parse(&base.url).map_err(|source| ChatSetupError::AnthropicBase {
        model_name: resolved.model_group.clone(),
        source,
    })?;
    // get_api_base reports the deployment's own api_base; the adapter appends the suffix when it calls
    configured
        .unwrap_or_default()
        .clone_into(&mut resolved.api_base);
    Ok(())
}

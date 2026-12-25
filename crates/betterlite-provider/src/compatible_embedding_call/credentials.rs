use betterlite_config::sections::compatible_provider_settings::Settings;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use crate::compatible_providers::credentials::{Link, first_set};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Resolved};

const OPENAI_LIKE_API_BASE: Link<'static> = Link::Variable("OPENAI_LIKE_API_BASE");
const OPENAI_LIKE_API_KEY: Link<'static> = Link::Variable("OPENAI_LIKE_API_KEY");

// the Compatible and SelfHosted stages for the shared arm; a call without a gateway runtime keeps its deployment
pub(crate) async fn stage(deployment: &mut Deployment) -> Result<(), OperationError> {
    let Some(runtime) = deployment.regional.clone() else {
        return Ok(());
    };
    let answer = openai_like(deployment, &runtime.compatible, &runtime.secrets).await?;
    answer.apply(deployment);
    Ok(())
}

// main.py's one openai_like, llamafile and lm_studio embedding arm: the base chain has no default, and the key chain runs only for a call that passed no key
pub(crate) async fn openai_like(
    deployment: &Deployment,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<Resolved, OperationError> {
    let base_chain = [
        Link::Text(Passed::from(deployment).api_base),
        Link::Text(settings.api_base.as_deref()),
        OPENAI_LIKE_API_BASE,
    ];
    let api_base = first_set(&base_chain, secrets).await?;
    // the arm's `if api_key is None` keeps a passed key even when it is empty
    let api_key = if deployment.api_key.is_some() {
        None
    } else {
        let key_chain = [
            Link::Key(settings.api_key.as_ref()),
            Link::Key(settings.openai_like_key.as_ref()),
            OPENAI_LIKE_API_KEY,
        ];
        first_set(&key_chain, secrets).await?
    };
    Ok(Resolved {
        api_key,
        api_base: api_base.map(|text| text.expose_secret().to_owned()),
    })
}

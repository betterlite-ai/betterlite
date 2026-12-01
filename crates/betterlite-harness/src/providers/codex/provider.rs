use crate::context::{EndpointAccess, SessionContext};
use crate::sandbox::Sandbox;

use super::config::CODEX_TOKEN_ENV;

pub(super) fn provider_overrides<S>(
    context: &SessionContext<S>,
    endpoint: &EndpointAccess,
) -> Vec<String>
where
    S: Sandbox,
{
    let base = format!(
        "{}/v1",
        context
            .sandbox
            .host_url(endpoint.port)
            .trim_end_matches('/')
    );
    vec![
        "model_provider=litellm".to_owned(),
        "model_providers.litellm.name=litellm".to_owned(),
        format!(
            "model_providers.litellm.base_url={}",
            serde_json::Value::String(base)
        ),
        format!("model_providers.litellm.env_key={CODEX_TOKEN_ENV}"),
        "model_providers.litellm.wire_api=responses".to_owned(),
        "approval_policy=never".to_owned(),
    ]
}

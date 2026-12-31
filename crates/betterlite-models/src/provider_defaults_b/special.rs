use secrecy::SecretString;

use crate::identity::provider_id::ProviderId;
use crate::provider_defaults_b::environment::EnvironmentLookup;
use crate::provider_defaults_b::error::ProviderDefaultsError;
use crate::provider_defaults_b::globals::GlobalCredentials;
use crate::provider_defaults_b::model::{ProviderDefaultsRequest, ResolvedProvider};

fn chain<E>(explicit: Option<&str>, global: Option<&str>, env_var: &str, env: &E) -> Option<String>
where
    E: EnvironmentLookup + ?Sized,
{
    explicit
        .map(ToOwned::to_owned)
        .or_else(|| global.map(ToOwned::to_owned))
        .or_else(|| env.lookup(env_var))
}

// Shares the base/key fallback chain between xai, inception and lemonade: only names and guards differ.
pub struct SpecialDefaults {
    pub base_env_var: &'static str,
    pub default_base: &'static str,
    pub key_env_var: &'static str,
    pub global_key: fn(&GlobalCredentials) -> Option<&str>,
    // An explicit base without an explicit key skips every credential fallback, matching litellm's guard.
    pub guard_key_on_base: bool,
    pub default_key: Option<&'static str>,
}

pub const SPECIAL_TABLE: &[(ProviderId, SpecialDefaults)] = &[
    (
        ProviderId::Xai,
        SpecialDefaults {
            base_env_var: "XAI_API_BASE",
            default_base: "https://api.x.ai/v1",
            key_env_var: "XAI_API_KEY",
            global_key: |globals| {
                globals
                    .xai_key
                    .as_ref()
                    .map(secrecy::ExposeSecret::expose_secret)
            },
            guard_key_on_base: false,
            default_key: None,
        },
    ),
    (
        ProviderId::Inception,
        SpecialDefaults {
            base_env_var: "INCEPTION_API_BASE",
            default_base: "https://api.inceptionlabs.ai/v1",
            key_env_var: "INCEPTION_API_KEY",
            global_key: |globals| {
                globals
                    .inception_key
                    .as_ref()
                    .map(secrecy::ExposeSecret::expose_secret)
            },
            guard_key_on_base: true,
            default_key: None,
        },
    ),
    (
        ProviderId::Lemonade,
        SpecialDefaults {
            base_env_var: "LEMONADE_API_BASE",
            default_base: "http://localhost:8000/api/v1",
            key_env_var: "LEMONADE_API_KEY",
            global_key: |globals| {
                globals
                    .lemonade_key
                    .as_ref()
                    .map(secrecy::ExposeSecret::expose_secret)
            },
            guard_key_on_base: true,
            default_key: Some("lemonade"),
        },
    ),
];

pub fn resolve_special<E>(
    api_base: Option<&str>,
    api_key: Option<SecretString>,
    defaults: &SpecialDefaults,
    globals: &GlobalCredentials,
    env: &E,
) -> (Option<String>, Option<SecretString>)
where
    E: EnvironmentLookup + ?Sized,
{
    let base = Some(
        chain(api_base, None, defaults.base_env_var, env)
            .unwrap_or_else(|| defaults.default_base.to_owned()),
    );
    let key_allowed = !defaults.guard_key_on_base || api_base.is_none() || api_key.is_some();
    let key = key_allowed
        .then(|| {
            api_key
                .or_else(|| (defaults.global_key)(globals).map(SecretString::from))
                .or_else(|| env.secret(defaults.key_env_var))
        })
        .flatten()
        .or_else(|| defaults.default_key.map(SecretString::from));
    (base, key)
}

// Mirrors RAGFlowConfig._parse_ragflow_model: a valid model is ragflow/{chat|agent}/{id}/{model...}.
fn validate_ragflow_model(model: &str) -> Result<(), ProviderDefaultsError> {
    let parts: Vec<&str> = model.split('/').collect();
    let valid = parts.len() >= 4
        && parts.first() == Some(&"ragflow")
        && matches!(parts.get(1), Some(&"chat" | &"agent"));
    if valid {
        Ok(())
    } else {
        Err(ProviderDefaultsError::InvalidRagflowModel {
            model: model.to_owned(),
        })
    }
}

pub fn resolve_ragflow<E>(
    request: ProviderDefaultsRequest,
    globals: &GlobalCredentials,
    env: &E,
) -> Result<ResolvedProvider, ProviderDefaultsError>
where
    E: EnvironmentLookup + ?Sized,
{
    let rewritten = format!("ragflow/{}", request.model);
    validate_ragflow_model(&rewritten)?;
    let base = chain(
        request.api_base.as_deref(),
        globals.api_base.as_deref(),
        "RAGFLOW_API_BASE",
        env,
    );
    Ok(ResolvedProvider {
        model: rewritten,
        api_base: base,
        api_key: request
            .api_key
            .or_else(|| globals.api_key.clone())
            .or_else(|| env.secret("RAGFLOW_API_KEY")),
    })
}

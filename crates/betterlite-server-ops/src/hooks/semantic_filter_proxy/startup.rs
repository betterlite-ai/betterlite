use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_env::EnvError;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::SemanticFilterSlot;
use crate::hooks::mcp_semantic_filter::{
    SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
};

const ENVIRON_PREFIX: &str = "os.environ/";

#[derive(Debug, thiserror::Error)]
pub enum FilterBlockError {
    #[error("litellm_settings.mcp_semantic_tool_filter must be a mapping")]
    NotMapping,
    #[error("litellm_settings.mcp_semantic_tool_filter.{field} must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
    #[error(
        "litellm_settings.mcp_semantic_tool_filter.{field} could not be read from its secret source"
    )]
    Lookup {
        field: &'static str,
        #[source]
        source: SecretLookupError,
    },
    #[error(transparent)]
    Environment(#[from] EnvError),
}

// where an os.environ/ value is read, as _check_for_os_environ_vars reads the whole config before startup
#[derive(Clone)]
pub struct BlockSources {
    pub secrets: Arc<SecretLookup>,
    pub environment: BTreeMap<String, String>,
}

// the shared env parser turns a referenced variable's text into the field's type
type FromEnvironment = fn(&str, &str) -> Result<Option<ConfigValue>, EnvError>;

struct FieldRule<T> {
    name: &'static str,
    expected: &'static str,
    from_environment: FromEnvironment,
    read: fn(&ConfigValue) -> Option<T>,
}

pub async fn start_semantic_filter(
    settings: Option<&SemanticToolFilterConfig>,
    router: Option<&Arc<dyn SemanticFilterRuntime>>,
    slot: &SemanticFilterSlot,
) {
    let Some(config) = settings.filter(|config| config.enabled == Some(true)) else {
        tracing::debug!(
            "Semantic tool filter not configured or not enabled, skipping initialization"
        );
        return;
    };
    tracing::debug!(
        "Initializing semantic tool filter: llm_router={}, config={config:?}",
        router.is_some()
    );
    let Some(hook) = SemanticToolFilterHook::initialize_from_config(Some(config), router).await
    else {
        tracing::warn!("Semantic tool filter hook was configured but failed to initialize");
        return;
    };
    tracing::debug!("Semantic tool filter hook registered");
    // a second hook keeps the first, and add says so at debug as add_litellm_callback does
    let _kept = slot.add(hook);
}

// the lifespan's raw litellm_settings.mcp_semantic_tool_filter; a block of the wrong shape fails like LiteLLM's guarded call
pub async fn initialize_from_block(
    block: Option<&ConfigValue>,
    sources: &BlockSources,
    router: Option<&Arc<dyn SemanticFilterRuntime>>,
    slot: &SemanticFilterSlot,
) {
    // a null block is an absent one, so it skips without the failure line
    let present = block.filter(|value| !matches!(value, ConfigValue::Null));
    let read = present.map(|value| filter_config(value, sources));
    let settings = match read.transpose() {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::error!("Semantic filter init failed: {error}");
            return;
        }
    };
    start_semantic_filter(settings.as_ref(), router, slot).await;
}

pub(super) fn filter_config(
    block: &ConfigValue,
    sources: &BlockSources,
) -> Result<SemanticToolFilterConfig, FilterBlockError> {
    let ConfigValue::Object(fields) = block else {
        return Err(FilterBlockError::NotMapping);
    };
    let enabled = FieldRule {
        name: "enabled",
        expected: "a boolean",
        from_environment: |name, text| {
            let flag = betterlite_env::flag(name, text)?;
            Ok(flag.map(ConfigValue::Bool))
        },
        read: |value| {
            let ConfigValue::Bool(flag) = value else {
                return None;
            };
            Some(*flag)
        },
    };
    let embedding_model = FieldRule {
        name: "embedding_model",
        expected: "a string",
        // an empty variable counts as unset, as the shared parser treats it for every other field
        from_environment: |_name, text| {
            let given = !text.trim().is_empty();
            Ok(given.then(|| ConfigValue::Text(text.to_owned())))
        },
        read: |value| {
            let ConfigValue::Text(text) = value else {
                return None;
            };
            Some(text.clone())
        },
    };
    let top_k = FieldRule {
        name: "top_k",
        expected: "an integer",
        from_environment: |name, text| {
            let count = betterlite_env::number::<i64>(name, text)?;
            Ok(count.map(|value| ConfigValue::Number(Number::from(value))))
        },
        read: |value| {
            let ConfigValue::Number(number) = value else {
                return None;
            };
            number.as_i64()
        },
    };
    let similarity_threshold = FieldRule {
        name: "similarity_threshold",
        expected: "a number",
        from_environment: |name, text| {
            let Some(value) = betterlite_env::number::<f64>(name, text)? else {
                return Ok(None);
            };
            let number = Number::from_f64(value).ok_or_else(|| EnvError::Number {
                name: name.to_owned(),
            })?;
            Ok(Some(ConfigValue::Number(number)))
        },
        read: |value| {
            let ConfigValue::Number(number) = value else {
                return None;
            };
            number.as_f64()
        },
    };
    Ok(SemanticToolFilterConfig {
        enabled: field(fields, sources, &enabled)?,
        embedding_model: field(fields, sources, &embedding_model)?,
        top_k: field(fields, sources, &top_k)?,
        similarity_threshold: field(fields, sources, &similarity_threshold)?,
    })
}

// an absent or null key, or a reference to an unset variable, keeps the hook's own default
fn field<T>(
    fields: &ConfigObject,
    sources: &BlockSources,
    rule: &FieldRule<T>,
) -> Result<Option<T>, FilterBlockError> {
    let value = match fields.get(rule.name) {
        None | Some(ConfigValue::Null) => return Ok(None),
        Some(ConfigValue::Text(reference)) if reference.starts_with(ENVIRON_PREFIX) => {
            let Some(resolved) = environment_value(reference, sources, rule)? else {
                return Ok(None);
            };
            resolved
        }
        Some(given) => given.clone(),
    };
    (rule.read)(&value)
        .map(Some)
        .ok_or(FilterBlockError::Field {
            field: rule.name,
            expected: rule.expected,
        })
}

// get_secret answers true and false as a bool, and any other text goes through the field's own parser
fn environment_value<T>(
    reference: &str,
    sources: &BlockSources,
    rule: &FieldRule<T>,
) -> Result<Option<ConfigValue>, FilterBlockError> {
    let secret = sources
        .secrets
        .get_secret(&sources.environment, reference, None)
        .map_err(|source| FilterBlockError::Lookup {
            field: rule.name,
            source,
        })?;
    let name = reference.strip_prefix(ENVIRON_PREFIX).unwrap_or(reference);
    match secret {
        None => Ok(None),
        Some(SecretValue::Bool(flag)) => Ok(Some(ConfigValue::Bool(flag))),
        Some(SecretValue::Text(text)) => Ok((rule.from_environment)(name, text.expose_secret())?),
    }
}

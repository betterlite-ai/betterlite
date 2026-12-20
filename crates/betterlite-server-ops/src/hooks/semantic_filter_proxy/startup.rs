use std::sync::Arc;

use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};

use super::SemanticFilterSlot;
use crate::hooks::mcp_semantic_filter::{
    SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FilterBlockError {
    #[error("litellm_settings.mcp_semantic_tool_filter must be a mapping")]
    NotMapping,
    #[error("litellm_settings.mcp_semantic_tool_filter.{field} must be {expected}")]
    Field {
        field: &'static str,
        expected: &'static str,
    },
}

pub async fn initialize_semantic_tool_filter(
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
    router: Option<&Arc<dyn SemanticFilterRuntime>>,
    slot: &SemanticFilterSlot,
) {
    // a null block is an absent one, so it skips without the failure line
    let present = block.filter(|value| !matches!(value, ConfigValue::Null));
    let settings = match present.map(filter_config).transpose() {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::error!("Semantic filter init failed: {error}");
            return;
        }
    };
    initialize_semantic_tool_filter(settings.as_ref(), router, slot).await;
}

pub(super) fn filter_config(
    block: &ConfigValue,
) -> Result<SemanticToolFilterConfig, FilterBlockError> {
    let ConfigValue::Object(fields) = block else {
        return Err(FilterBlockError::NotMapping);
    };
    Ok(SemanticToolFilterConfig {
        enabled: field(fields, "enabled", "a boolean", |value| {
            let ConfigValue::Bool(flag) = value else {
                return None;
            };
            Some(*flag)
        })?,
        embedding_model: field(fields, "embedding_model", "a string", |value| {
            let ConfigValue::Text(text) = value else {
                return None;
            };
            Some(text.clone())
        })?,
        top_k: field(fields, "top_k", "an integer", |value| {
            let ConfigValue::Number(number) = value else {
                return None;
            };
            number.as_i64()
        })?,
        similarity_threshold: field(fields, "similarity_threshold", "a number", |value| {
            let ConfigValue::Number(number) = value else {
                return None;
            };
            number.as_f64()
        })?,
    })
}

// an absent or null key keeps the hook's own default
fn field<T>(
    fields: &ConfigObject,
    name: &'static str,
    expected: &'static str,
    read: fn(&ConfigValue) -> Option<T>,
) -> Result<Option<T>, FilterBlockError> {
    match fields.get(name) {
        None | Some(ConfigValue::Null) => Ok(None),
        Some(value) => read(value).map(Some).ok_or(FilterBlockError::Field {
            field: name,
            expected,
        }),
    }
}

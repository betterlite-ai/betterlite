use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_config::vertex::{GeminiThinkingSettings, VertexDispatchSettings};
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_vertex::gemini_options::assembly::{OptionsContext, map_options};
use betterlite_vertex::gemini_options::defaults::OptionSettings;
use betterlite_vertex::gemini_options::error::GeminiOptionsError;
use betterlite_vertex::gemini_thinking::settings::{
    MinimalEffortSupport, ThinkingBudgets, ThinkingSettings,
};

use super::error::warn_rejection;

// LiteLLM's map_openai_params: the caller's OpenAI names become the Gemini fields the request builder reads
pub(crate) fn mapped_options(
    non_default: &Object,
    model: &str,
    settings: &VertexDispatchSettings,
    catalog: &ModelCatalog,
) -> Result<Object, VertexChatFailure> {
    let options = OptionSettings::default();
    let schema = SchemaSettings::default();
    let thinking = thinking_settings(&settings.thinking);
    let support = CatalogMinimalSupport { catalog };
    // LiteLLM's non_default_params comprehension leaves out every dropped name and the policy itself
    let dropped = dropped_params(non_default);
    let mut filtered = Object::new();
    for (name, value) in non_default {
        if name.as_str() != "additional_drop_params" && !dropped.contains(&name.as_str()) {
            filtered.insert(name.clone(), value.clone());
        }
    }
    let context = OptionsContext {
        model,
        non_default: &filtered,
        settings: &options,
        schema: &schema,
        thinking: &thinking,
        support: &support,
    };
    let mut optional = Object::new();
    map_options(&filtered, &mut optional, &context).map_err(|error| rejection(&error))?;
    // LiteLLM's add_provider_specific_params_to_optional_params copies every other option outside the OpenAI set as given
    for (name, value) in &filtered {
        if !OPENAI_PARAMS.contains(&name.as_str()) && !matches!(value, Json::Null) {
            optional.insert(name.clone(), value.clone());
        }
    }
    Ok(optional)
}

// LiteLLM's _should_drop_param drops a name only when additional_drop_params is a list that holds it
fn dropped_params(non_default: &Object) -> Vec<&str> {
    let Some(Json::List(items)) = non_default.get("additional_drop_params") else {
        return Vec::new();
    };
    items.iter().filter_map(Json::as_str).collect()
}

#[rustfmt::skip] const OPENAI_PARAMS: [&str; 45] = ["functions", "function_call", "temperature", "top_p", "n", "stream", "stream_options", "stop", "max_tokens", "max_completion_tokens", "modalities", "prediction", "audio", "presence_penalty", "frequency_penalty", "logit_bias", "user", "model", "custom_llm_provider", "response_format", "seed", "tools", "tool_choice", "max_retries", "logprobs", "top_logprobs", "extra_headers", "api_version", "parallel_tool_calls", "drop_params", "allowed_openai_params", "additional_drop_params", "messages", "reasoning_effort", "verbosity", "thinking", "web_search_options", "include_server_side_tool_invocations", "service_tier", "safety_identifier", "prompt_cache_key", "prompt_cache_retention", "store", "metadata", "context_management"];

// a bad option is the caller's own refusal, answered before any provider request goes out
fn rejection(error: &GeminiOptionsError) -> VertexChatFailure {
    warn_rejection(error);
    VertexChatFailure::Rejected {
        status: error.status().unwrap_or(500),
        kind: VertexRejection::Body,
        message: error.to_string(),
    }
}

// B1309's budgets in LiteLLM's constants order, in the shape the option mapper reads
const fn thinking_settings(configured: &GeminiThinkingSettings) -> ThinkingSettings {
    let [
        minimal,
        minimal_flash,
        minimal_pro,
        minimal_flash_lite,
        low,
        medium,
        high,
        disable,
    ] = configured.budgets;
    ThinkingSettings {
        budgets: ThinkingBudgets {
            minimal,
            minimal_flash,
            minimal_pro,
            minimal_flash_lite,
            low,
            medium,
            high,
            disable,
        },
        default_thinking_level_low: configured.default_thinking_level_low,
    }
}

// LiteLLM's is_explicitly_disabled_factory reads supports_minimal_reasoning_effort from the model cost map
struct CatalogMinimalSupport<'catalog> {
    catalog: &'catalog ModelCatalog,
}

impl MinimalEffortSupport for CatalogMinimalSupport<'_> {
    fn disables_minimal(&self, model: &str) -> bool {
        self.catalog
            .lookup
            .get(model)
            .and_then(|canonical| self.catalog.entries.get(canonical.as_ref()))
            .is_some_and(|entry| {
                entry
                    .fields
                    .capabilities
                    .reasoning
                    .supports_min_reasoning_effort
                    == Some(false)
            })
    }
}

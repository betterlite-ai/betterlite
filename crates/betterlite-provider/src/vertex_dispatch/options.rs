use betterlite_config::sections::vertex_schema_shaping::Settings as SchemaSettings;
use betterlite_config::vertex::{GeminiThinkingSettings, VertexDispatchSettings};
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_prompts::arguments::json::Object;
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
    let context = OptionsContext {
        model,
        non_default,
        settings: &options,
        schema: &schema,
        thinking: &thinking,
        support: &support,
    };
    let mut optional = Object::new();
    map_options(non_default, &mut optional, &context).map_err(rejection)?;
    // LiteLLM's request builder pops extra_body out of the options and merges it into the body
    if let Some(extra) = non_default.get("extra_body") {
        optional.insert(String::from("extra_body"), extra.clone());
    }
    Ok(optional)
}

// a bad option is the caller's own refusal, answered before any provider request goes out
fn rejection(error: GeminiOptionsError) -> VertexChatFailure {
    warn_rejection(&error);
    VertexChatFailure::Rejected {
        status: error.status().unwrap_or(500),
        kind: VertexRejection::Body,
        message: error.to_string(),
    }
}

// B1309's budgets in LiteLLM's constants order, in the shape the option mapper reads
fn thinking_settings(configured: &GeminiThinkingSettings) -> ThinkingSettings {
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

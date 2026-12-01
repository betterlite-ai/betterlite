use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::lookup::capabilities::{CapabilityFlag, CapabilityView};
use betterlite_models::lookup::info::{ModelInfoError, ModelQuery};
use betterlite_models::lookup::resolve::find_info;
use betterlite_models::metadata::levels::ReasoningEffort;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;

use super::{LookupFailed, PROVIDER, TogetherCapabilities, TogetherFlag};

const fn capability(flag: TogetherFlag) -> CapabilityFlag {
    match flag {
        TogetherFlag::SupportsFunctionCalling => CapabilityFlag::FunctionCalling,
        TogetherFlag::SupportsResponseSchema => CapabilityFlag::ResponseSchema,
        TogetherFlag::SupportsReasoning => CapabilityFlag::Reasoning,
    }
}

fn view(catalog: &ModelCatalog, model: &str) -> Result<Option<CapabilityView>, ModelInfoError> {
    let query = ModelQuery {
        model,
        provider: Some(PROVIDER),
    };
    find_info(catalog, &BEDROCK_NAMES, &query).map(|found| found.map(|info| info.capabilities))
}

// the entry the provider-prefixed lookup names, before any fill-in value is laid over it
fn entry<'catalog>(catalog: &'catalog ModelCatalog, model: &str) -> Option<&'catalog CatalogEntry> {
    let prefixed = format!("{PROVIDER}/{model}");
    [prefixed.as_str(), model].into_iter().find_map(|name| {
        let canonical = catalog.lookup.get(name)?;
        catalog.entries.get(canonical.as_ref())
    })
}

fn level_name(level: ReasoningEffort) -> String {
    String::from(match level {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    })
}

// litellm.supports_function_calling, supports_response_schema and supports_reasoning, plus the stored flags.
impl TogetherCapabilities for ModelCatalog {
    fn check(&self, wanted: TogetherFlag, model: &str) -> Result<bool, LookupFailed> {
        let found = view(self, model).map_err(|error| LookupFailed {
            message: error.to_string(),
        })?;
        Ok(found.is_some_and(|view| view.get(capability(wanted)) == Some(true)))
    }

    fn registry_flag(&self, wanted: TogetherFlag, model: &str) -> Option<bool> {
        let found = entry(self, model)?;
        CapabilityView::from_fields(&found.fields.capabilities).get(capability(wanted))
    }

    fn declared_reasoning_efforts(&self, model: &str) -> Option<Vec<String>> {
        let levels = &entry(self, model)?.fields.metadata.reasoning_effort_levels;
        if levels.is_empty() {
            return None;
        }
        Some(levels.iter().copied().map(level_name).collect())
    }
}

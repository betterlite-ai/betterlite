use std::future::{Future, ready};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::capabilities::CapabilityFlag;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::provider_info::provider_info;
use betterlite_models::lookup::resolve::find_info;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;

use super::{FireworksCapabilities, PROVIDER};

// _supports_factory: an unmapped model or a failed lookup answers from get_provider_info alone, so an unknown model keeps its tools
fn flag(catalog: &ModelCatalog, model: &str, wanted: CapabilityFlag) -> bool {
    let query = ModelQuery {
        model,
        provider: Some(PROVIDER),
    };
    let found = find_info(catalog, &BEDROCK_NAMES, &query).unwrap_or_else(|error| {
        tracing::debug!(%error, model, "the fireworks_ai capability lookup failed");
        None
    });
    found.map_or_else(
        || provider_info(catalog, model, Some(PROVIDER)).get(wanted) == Some(true),
        |info| info.capabilities.get(wanted) == Some(true),
    )
}

// litellm.supports_function_calling, supports_tool_choice and supports_reasoning over the bundled cost map.
impl FireworksCapabilities for ModelCatalog {
    fn supports_function_calling(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(self, model, CapabilityFlag::FunctionCalling))
    }

    fn supports_tool_choice(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(self, model, CapabilityFlag::ToolChoice))
    }

    fn supports_reasoning(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(self, model, CapabilityFlag::Reasoning))
    }
}

// The provider crate holds the cost map behind an Arc and passes a shared reference as the capability source.
impl FireworksCapabilities for &ModelCatalog {
    fn supports_function_calling(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(self, model, CapabilityFlag::FunctionCalling))
    }

    fn supports_tool_choice(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(self, model, CapabilityFlag::ToolChoice))
    }

    fn supports_reasoning(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(self, model, CapabilityFlag::Reasoning))
    }
}

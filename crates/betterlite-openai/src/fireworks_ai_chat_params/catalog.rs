use std::future::{Future, ready};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::capabilities::CapabilityFlag;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;

use super::{FireworksCapabilities, PROVIDER};

fn flag(catalog: &ModelCatalog, model: &str, wanted: CapabilityFlag) -> bool {
    let query = ModelQuery {
        model,
        provider: Some(PROVIDER),
    };
    match find_info(catalog, &BEDROCK_NAMES, &query) {
        Ok(found) => found.is_some_and(|info| info.capabilities.get(wanted) == Some(true)),
        Err(error) => {
            tracing::debug!(%error, model, "the fireworks_ai capability lookup failed");
            false
        }
    }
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
        ready(flag(*self, model, CapabilityFlag::FunctionCalling))
    }

    fn supports_tool_choice(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(*self, model, CapabilityFlag::ToolChoice))
    }

    fn supports_reasoning(&mut self, model: &str) -> impl Future<Output = bool> + Send {
        ready(flag(*self, model, CapabilityFlag::Reasoning))
    }
}

use betterlite_azure::passthrough::config::AzurePassthroughConfig;
use betterlite_context::resource_config_selection::passthrough::PassthroughConfigTag;
use betterlite_foundry::passthrough::plan::FoundryPassthroughPlan;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_openai::gigachat_passthrough::GigachatPassthroughConfig;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughTarget,
};

use super::super::config::{PassthroughCallConfig, foundry_plan};
use super::foundry::foundry_result;
use super::{Ask, azure_result, gigachat_result, hook};

// base_llm_passthrough_config.handle_collected_chunks for the tag the call picked
pub(crate) fn handle_collected_chunks(
    config: &PassthroughCallConfig,
    all_chunks: &[String],
    logging_obj: &mut dyn PassthroughLogging,
    target: &PassthroughTarget<'_>,
) -> Option<SuccessResult> {
    let ask = Ask::Chunks(all_chunks);
    match config.tag {
        PassthroughConfigTag::Azure => {
            let azure: AzurePassthroughConfig = AzurePassthroughConfig::default();
            let (logged, named) = hook(&azure, ask, target, logging_obj)?;
            azure_result(logged, named)
        }
        PassthroughConfigTag::AzureAI => {
            let plan: FoundryPassthroughPlan = foundry_plan(Object::new());
            let (logged, named) = hook(&plan, ask, target, logging_obj)?;
            foundry_result(logged, named)
        }
        PassthroughConfigTag::GigaChat => {
            let gigachat = GigachatPassthroughConfig::default();
            let (logged, _) = hook(&gigachat, ask, target, logging_obj)?;
            gigachat_result(logged)
        }
        // NVIDIA NIM has no stream hook, VLLM and Watsonx define none, and B10184 builds Bedrock's collector
        PassthroughConfigTag::NvidiaNim
        | PassthroughConfigTag::VLLM
        | PassthroughConfigTag::Watsonx
        | PassthroughConfigTag::Bedrock
        | PassthroughConfigTag::BedrockMantle => None,
    }
}

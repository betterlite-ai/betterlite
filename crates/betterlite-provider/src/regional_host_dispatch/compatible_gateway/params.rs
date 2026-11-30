use betterlite_openai::ai21_chat;
use betterlite_openai::dashscope_chat::DashscopeChatConfig;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, Object as OpenAiObject, OpenAiConfig,
    OpenAiSettings,
};
use betterlite_openai::tencent_chat::{self, TencentParams};
use betterlite_openai::volcengine_chat;
use betterlite_prompts::arguments::json::{Json, Object};

use crate::operation::OperationError;
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::gateway::{Regional, failure, unavailable};

// The seven arms all run an OpenAI chat config whose supported names and mapper differ per provider.
pub(super) fn supported_names(
    regional: Regional,
    model: &str,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<Vec<&'static str>, OperationError> {
    match regional {
        Regional::Dashscope | Regional::Qwencloud | Regional::QwenAiPlatform => {
            Ok(DashscopeChatConfig::supported_params(model, catalog))
        }
        Regional::Ai21Chat => Ok(ai21_chat::SUPPORTED_OPENAI_PARAMS.to_vec()),
        Regional::Modelscope => Ok(openai_config().supported_params(model, catalog)),
        Regional::Tencent => Ok(tencent_chat::supported_params(
            model,
            &openai_config(),
            catalog,
            reasons(deployment, model),
        )),
        Regional::Volcengine => Ok(volcengine_chat::params::SUPPORTED_OPENAI_PARAMS.to_vec()),
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => Err(unavailable(regional)),
    }
}

pub(super) fn mapped(
    regional: Regional,
    standard: &OpenAiObject,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<Object, OperationError> {
    let mut optional = OpenAiObject::new();
    match regional {
        Regional::Ai21Chat => ai21_chat::map_openai_params(standard, &mut optional),
        Regional::Volcengine => volcengine_chat::params::map_openai_params(standard, &mut optional)
            .map_err(|error| failure(error.to_string()))?,
        Regional::Tencent => TencentParams {
            config: &openai_config(),
            catalog,
            supports_reasoning: reasons(deployment, &deployment.model),
            // the adaptive rewrite reads a capability betterlite has no source for, so an enabled payload stays as sent
            supports_adaptive_thinking: false,
        }
        .map(&deployment.model, standard, &mut optional),
        Regional::Dashscope
        | Regional::Qwencloud
        | Regional::QwenAiPlatform
        | Regional::Modelscope => {
            optional.clone_from(standard);
        }
        Regional::Gigachat | Regional::Minimax | Regional::NlpCloud => {
            return Err(unavailable(regional));
        }
    }
    body::convert(optional)
}

fn openai_config() -> OpenAiConfig {
    OpenAiConfig {
        // ModelScope and Tencent extend LiteLLM's plain OpenAIGPTConfig, without OpenAIConfig's unknown-model reasoning_effort
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    }
}

fn reasons(deployment: &Deployment, model: &str) -> bool {
    deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.supports_reasoning(model, tencent_chat::PROVIDER))
}

// add_provider_specific_params_to_optional_params: the caller's own provider names go under extra_body, over the map's.
pub(super) fn merge_extra(optional: &mut Object, provider: Object) -> Result<(), OperationError> {
    if provider.is_empty() {
        return Ok(());
    }
    let mut extra = match optional.shift_remove("extra_body") {
        None => Object::new(),
        Some(Json::Object(existing)) => existing,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(failure(String::from(
                "the extra_body parameter is not an object",
            )));
        }
    };
    extra.extend(provider);
    optional.insert(String::from("extra_body"), Json::Object(extra));
    Ok(())
}

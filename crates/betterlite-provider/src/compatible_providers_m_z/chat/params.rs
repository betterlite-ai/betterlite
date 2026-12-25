use super::Context;
use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::edenai_chat::ReasoningLookup;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, Object as OpenAiObject, OpenAiConfig,
    OpenAiSettings,
};
use betterlite_openai::sail_chat::{self, MapRequest, SailChatConfig};
use betterlite_openai::sail_common::SailSettings;
use betterlite_openai::sambanova_chat;
use betterlite_openai::small_chat_hosts::{
    self, CompletionTokenRename, maritalk::MaritalkConfig, meta_llama::LlamaAPIConfig, moonshot,
    morph::MorphChatConfig, nadir::NadirConfig, nebius::NebiusConfig, nscale::NscaleConfig,
    v0::V0ChatConfig, wandb::WandbConfig, zai::ZaiChatConfig,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use thiserror::Error;

use crate::compatible_providers_m_z::support::rejected;
use crate::operation::OperationError;
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::StandardParameters;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

// The lookup a leaf asks `litellm.supports_reasoning(model, provider)` about, answered from the catalog.
#[derive(Debug, Error)]
#[error("the reasoning capability lookup failed")]
pub(super) struct ReasoningUnavailable;

pub(super) struct Reasoning<'deployment> {
    pub runtime: Option<&'deployment RegionalRuntime>,
    pub provider: &'static str,
}

impl ReasoningLookup for Reasoning<'_> {
    type Error = ReasoningUnavailable;

    fn supports_reasoning(&self, model: &str) -> Result<bool, Self::Error> {
        Ok(self.runtime.is_some_and(|runtime| {
            runtime
                .reasoning_flags(model, self.provider)
                .supports_reasoning
        }))
    }
}

pub(super) fn supported(context: &Context<'_>) -> Vec<&'static str> {
    let model = &context.chat.model;
    let provider = context.provider;
    let catalog = context.catalog;
    let reasoning = &context.reasoning;
    if provider == ProviderId::Maritalk {
        return MaritalkConfig::supported_params();
    }
    if provider == ProviderId::Nadir {
        return NadirConfig::supported_params();
    }
    if provider == ProviderId::Moonshot {
        return moonshot::supported_params(reasoning, model, catalog);
    }
    if provider == ProviderId::Morph {
        return MorphChatConfig::supported_params(model);
    }
    if provider == ProviderId::Nscale {
        return NscaleConfig::supported_params(model);
    }
    if provider == ProviderId::V0 {
        return V0ChatConfig::supported_params(model);
    }
    if provider == ProviderId::Wandb {
        return WandbConfig::supported_params(reasoning, model, catalog);
    }
    if provider == ProviderId::Zai {
        return ZaiChatConfig::supported_params(reasoning, model);
    }
    if provider == ProviderId::Sambanova {
        return sambanova_chat::supported_openai_params(function_calling(context.deployment));
    }
    if provider == ProviderId::Sail {
        return sail_chat::supported_params(model, catalog);
    }
    parent_supported(model, catalog)
}

pub(super) fn map(
    context: &Context<'_>,
    listed: &StandardParameters,
    supported: &[&'static str],
) -> Result<Object, OperationError> {
    if matches!(
        context.provider,
        ProviderId::Maritalk
            | ProviderId::Morph
            | ProviderId::V0
            | ProviderId::Sambanova
            | ProviderId::Zai
    ) {
        return copy_supported(&listed.standard, supported);
    }
    if matches!(
        context.provider,
        ProviderId::Nebius | ProviderId::Moonshot | ProviderId::Wandb
    ) {
        return object_mapping(context, &listed.standard);
    }
    if context.provider == ProviderId::Sail {
        let mut mapped = listed.standard.clone();
        sail_config(context.settings)
            .map_openai_params(MapRequest {
                model: &context.chat.model,
                non_default_params: &listed.standard,
                optional_params: &mut mapped,
                catalog: context.catalog,
                drop_params: listed.call_drop || context.settings.drop_params,
            })
            .map_err(rejected)?;
        return convert(mapped);
    }
    parent_mapping(context, &listed.standard)
}

fn object_mapping(
    context: &Context<'_>,
    standard: &OpenAiObject,
) -> Result<Object, OperationError> {
    let model = &context.chat.model;
    let reasoning = &context.reasoning;
    let catalog = context.catalog;
    let requested: Object = convert(standard)?;
    let mut mapped = Object::new();
    if context.provider == ProviderId::Nebius {
        NebiusConfig::map_openai_params(model, &requested, &mut mapped, catalog);
    } else if context.provider == ProviderId::Moonshot {
        moonshot::map_openai_params(reasoning, model, &requested, &mut mapped, catalog);
    } else {
        WandbConfig::map_openai_params(reasoning, model, &requested, &mut mapped, catalog);
    }
    Ok(mapped)
}

pub(super) const fn sail_config(settings: &Settings) -> SailChatConfig {
    SailChatConfig {
        settings: SailSettings {
            global_drop_params: settings.drop_params,
        },
    }
}

fn parent_mapping(
    context: &Context<'_>,
    standard: &OpenAiObject,
) -> Result<Object, OperationError> {
    let mut mapped = OpenAiObject::new();
    if context.provider == ProviderId::Llama {
        LlamaAPIConfig::map_openai_params(
            standard,
            &mut mapped,
            &context.chat.model,
            context.catalog,
        );
        return convert(mapped);
    }
    let parent = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    ChatParams {
        config: &parent,
        catalog: context.catalog,
        replace_max_completion_tokens: false,
    }
    .map(&context.chat.model, standard, &mut mapped);
    convert(mapped)
}

fn copy_supported(
    standard: &OpenAiObject,
    supported: &[&'static str],
) -> Result<Object, OperationError> {
    let requested: Object = convert(standard)?;
    let mut mapped = Object::new();
    small_chat_hosts::map_supported(
        &requested,
        &mut mapped,
        supported,
        CompletionTokenRename::Keep,
    );
    Ok(mapped)
}

pub(super) fn parent_supported(model: &str, catalog: &CatalogCapabilities) -> Vec<&'static str> {
    OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    }
    .supported_params(model, catalog)
}

fn function_calling(deployment: &Deployment) -> bool {
    let Some(runtime) = deployment.regional.as_deref() else {
        return false;
    };
    let query = ModelQuery {
        model: &deployment.model,
        provider: Some("sambanova"),
    };
    find_info(
        &runtime.hosted.model_cost.load().catalog,
        &BEDROCK_NAMES,
        &query,
    )
    .ok()
    .flatten()
    .is_some_and(|info| info.capabilities.supports_function_calling == Some(true))
}

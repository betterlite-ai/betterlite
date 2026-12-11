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
        Ok(self
            .runtime
            .is_some_and(|runtime| runtime.supports_reasoning(model, self.provider)))
    }
}

pub(super) fn supported(
    provider: ProviderId,
    model: &str,
    catalog: &CatalogCapabilities,
    deployment: &Deployment,
    reasoning: &Reasoning<'_>,
) -> Vec<&'static str> {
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
        return sambanova_chat::supported_openai_params(function_calling(deployment));
    }
    if provider == ProviderId::Sail {
        return sail_chat::supported_params(model, catalog);
    }
    parent_supported(model, catalog)
}

pub(super) struct Mapping<'source, 'reasoning> {
    pub(super) provider: ProviderId,
    pub(super) model: &'source str,
    pub(super) catalog: &'source CatalogCapabilities,
    pub(super) deployment: &'source Deployment,
    pub(super) settings: &'source Settings,
    pub(super) reasoning: &'reasoning Reasoning<'source>,
    pub(super) listed: &'source StandardParameters,
}

pub(super) fn map(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    if let Some(copied) = copied(request) {
        return copied;
    }
    if request.provider == ProviderId::Nebius {
        return nebius(request);
    }
    if request.provider == ProviderId::Moonshot {
        return moonshot(request);
    }
    if request.provider == ProviderId::Wandb {
        return wandb(request);
    }
    if request.provider == ProviderId::Llama {
        return llama(request);
    }
    if request.provider == ProviderId::Sail {
        return sail(request);
    }
    parent(request)
}

fn copied(request: &Mapping<'_, '_>) -> Option<Result<Object, OperationError>> {
    let supported = if request.provider == ProviderId::Maritalk {
        MaritalkConfig::supported_params()
    } else if request.provider == ProviderId::Morph {
        MorphChatConfig::supported_params(request.model)
    } else if request.provider == ProviderId::V0 {
        V0ChatConfig::supported_params(request.model)
    } else if request.provider == ProviderId::Sambanova {
        sambanova_chat::supported_openai_params(function_calling(request.deployment))
    } else if request.provider == ProviderId::Zai {
        ZaiChatConfig::supported_params(request.reasoning, request.model)
    } else {
        return None;
    };
    Some(copy_supported(&request.listed.standard, &supported))
}

fn nebius(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    let requested: Object = convert(&request.listed.standard)?;
    let mut mapped = Object::new();
    NebiusConfig::map_openai_params(request.model, &requested, &mut mapped, request.catalog);
    Ok(mapped)
}

fn moonshot(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    let requested: Object = convert(&request.listed.standard)?;
    let mut mapped = Object::new();
    moonshot::map_openai_params(
        request.reasoning,
        request.model,
        &requested,
        &mut mapped,
        request.catalog,
    );
    Ok(mapped)
}

fn wandb(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    let requested: Object = convert(&request.listed.standard)?;
    let mut mapped = Object::new();
    WandbConfig::map_openai_params(
        request.reasoning,
        request.model,
        &requested,
        &mut mapped,
        request.catalog,
    );
    Ok(mapped)
}

fn llama(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    let mut mapped = OpenAiObject::new();
    LlamaAPIConfig::map_openai_params(
        &request.listed.standard,
        &mut mapped,
        request.model,
        request.catalog,
    );
    convert(mapped)
}

fn sail(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    let config = SailChatConfig {
        settings: SailSettings {
            global_drop_params: request.settings.drop_params,
        },
    };
    let mut mapped = request.listed.standard.clone();
    config
        .map_openai_params(MapRequest {
            model: request.model,
            non_default_params: &request.listed.standard,
            optional_params: &mut mapped,
            catalog: request.catalog,
            drop_params: request.listed.call_drop || request.settings.drop_params,
        })
        .map_err(rejected)?;
    convert(mapped)
}

fn parent(request: &Mapping<'_, '_>) -> Result<Object, OperationError> {
    let parent = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let mut mapped = OpenAiObject::new();
    ChatParams {
        config: &parent,
        catalog: request.catalog,
        replace_max_completion_tokens: false,
    }
    .map(request.model, &request.listed.standard, &mut mapped);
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
    find_info(&runtime.hosted.catalog, &BEDROCK_NAMES, &query)
        .ok()
        .flatten()
        .is_some_and(|info| info.capabilities.supports_function_calling == Some(true))
}

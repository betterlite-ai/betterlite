use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::capabilities::supported_params::get_supported_openai_params;
use betterlite_azure::azure_chat_base_policy::SUPPORTED_OPENAI_PARAMS as AZURE_PARAMS;
use betterlite_azure::chat_params::{gpt5, o_series};
use betterlite_bedrock::mantle_settings::chat::MantleChatConfig;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_models::model_capability_predicates::{
    CapabilityPredicates as _, CapabilityRequest, NamedCapability,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_openai::compatible_wire::ChatParams as WireParams;
use betterlite_openai::mistral_options;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_vertex::gemini_options::params::{self as gemini, ReasoningSupport as _};
use betterlite_vertex::partner_openai::ai21::Ai21Config;
use betterlite_vertex::partner_openai::gpt_oss::GptOssConfig;
use betterlite_vertex::partner_openai::llama::Llama3Config;
use betterlite_vertex::studio_chat;

use super::capabilities::{Reasoning, ReasoningLookup};
use super::families::{CatalogFamily, Family, GoogleFamily};
use super::openai;
use super::sources::Sources;
use crate::bedrock_dispatch::config_params::{ConfigParams, config_params};

pub(super) struct Lookup<'call> {
    pub(super) family: Family,
    pub(super) sources: &'call Sources<'call>,
    pub(super) catalog: &'call CatalogCapabilities,
}

// One config's get_supported_openai_params for one model name; an unported config has no list yet.
pub(super) async fn names(lookup: &Lookup<'_>, model: &str) -> Option<Vec<String>> {
    let sources = lookup.sources;
    let catalog = lookup.catalog;
    let mut keys = ModelCostKeys::default();
    let mut environment = sources.environment(&mut keys);
    let mut reasoning = Reasoning {
        environment: &mut environment,
        cost_map: sources.cost_map,
    };
    let listed = match lookup.family {
        Family::OpenAi(config) => {
            openai::parameters(sources.resolution, sources.cost_map, catalog, config, model)?
        }
        Family::AzureOpenAi => AZURE_PARAMS.to_vec(),
        Family::AzureOSeries => o_series::supported_params(&mut reasoning, model, catalog).await,
        Family::AzureGpt5 => gpt5::supported_params(&mut reasoning, model, catalog).await,
        Family::Catalog(family) => return catalog_names(family, lookup, model).await,
        Family::Google(family) => google_names(family, lookup, model).await,
        Family::Unported => return None,
    };
    Some(listed.into_iter().map(str::to_owned).collect())
}

// The Anthropic and Bedrock lists read the capability catalog, here the cost map the caller gave.
async fn catalog_names(
    family: CatalogFamily,
    lookup: &Lookup<'_>,
    model: &str,
) -> Option<Vec<String>> {
    let entries = &lookup.sources.cost_map.entries;
    let runtime: RawCatalog = entries
        .iter()
        .map(|(name, raw)| serde_json::from_str(raw.get()).map(|record| (name.clone(), record)))
        .collect::<Result<_, _>>()
        .ok()?;
    let patterns = CandidatePatterns::new().ok()?;
    let catalogs = CatalogSources {
        patterns: &patterns,
        runtime: &runtime,
        packaged: &runtime,
    };
    let mut keys = ModelCostKeys::default();
    let mut environment = lookup.sources.environment(&mut keys);
    let listed = match family {
        CatalogFamily::Anthropic => {
            get_supported_openai_params(model, Some("anthropic"), &mut environment, &catalogs).await
        }
        CatalogFamily::VertexAnthropic => {
            get_supported_openai_params(model, Some("vertex_ai"), &mut environment, &catalogs).await
        }
        CatalogFamily::Bedrock(tag) => {
            let config = MantleChatConfig::new(None).openai;
            let parent = WireParams {
                config: &config,
                catalog: lookup.catalog,
                replace_max_completion_tokens: false,
            };
            match config_params(tag, model, &parent, &mut environment, &catalogs).await {
                ConfigParams::Dynamic(dynamic) => return Some(dynamic),
                ConfigParams::Fixed(fixed) => fixed,
            }
        }
    };
    Some(listed.into_iter().map(str::to_owned).collect())
}

async fn google_names(family: GoogleFamily, lookup: &Lookup<'_>, model: &str) -> Vec<&'static str> {
    // each config asks supports_reasoning under its own provider name
    let provider = match family {
        GoogleFamily::Gemini | GoogleFamily::Llama | GoogleFamily::Ai21 | GoogleFamily::GptOss => {
            None
        }
        GoogleFamily::Studio => Some("gemini"),
        GoogleFamily::Mistral => Some("vertex_ai"),
    };
    let sources = lookup.sources;
    let support = ReasoningLookup { sources, provider };
    match family {
        GoogleFamily::Gemini => gemini::supported_openai_params(model, &support),
        GoogleFamily::Studio => studio_chat::supported_openai_params(model, &support),
        GoogleFamily::Llama => Llama3Config::supported_params(model, lookup.catalog),
        GoogleFamily::Ai21 => Ai21Config::supported_params(model, lookup.catalog),
        GoogleFamily::GptOss => {
            let request = CapabilityRequest {
                model,
                custom_llm_provider: None,
            };
            let mut keys = ModelCostKeys::default();
            let mut environment = sources.environment(&mut keys);
            let key = NamedCapability::FunctionCalling.key();
            let tools = environment.supports_factory(&request, key).await;
            GptOssConfig::supported_params(model, lookup.catalog, Some(tools))
        }
        GoogleFamily::Mistral => {
            mistral_options::supported_openai_params(model, support.supports_reasoning(model))
        }
    }
}

use std::collections::BTreeSet;
use std::convert::Infallible;

use betterlite_context::bedrock_config_selection::chat::BedrockRoute;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_context::chat_config_selection::facts::BedrockFacts;
use betterlite_context::chat_config_selection::selection::{ChatConfigRequest, select_chat_config};
use betterlite_context::chat_config_selection::table::ProviderConfigTable;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_context::chat_config_selection::vertex::VertexModelLists;
use betterlite_core::compatible_providers::DescriptorProjection;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use futures_util::FutureExt as _;

use self::fallback::branch;
use self::families::family;
use self::lists::{Lookup, names};
use self::sources::Sources;
use crate::bedrock_dispatch::selection::Probe;

mod bedrock;
mod capabilities;
mod compatible;
mod fallback;
mod families;
mod fixed;
mod lists;
mod openai;
mod platform;
mod sources;
mod tests;

// LiteLLM's get_supported_openai_params for the chat call type, over the cost map entries a caller gives.
pub struct ChatParams<'call, 'resolution> {
    pub resolution: &'call ResolutionContext<'resolution>,
    pub cost_map: &'call ModelCostMap,
}

impl ChatParams<'_, '_> {
    // The selected chat config's list for the model, joined with its list for a differing base model hint.
    #[must_use]
    pub fn supported(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
        base_model: Option<&str>,
    ) -> Option<Vec<String>> {
        self.supported_with_catalog(
            model,
            custom_llm_provider,
            base_model,
            &openai::catalog(self.resolution),
        )
    }

    // A router retains chat and text memberships even when a new price map replaces the model's row.
    #[must_use]
    pub fn supported_with_catalog(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
        base_model: Option<&str>,
        catalog: &CatalogCapabilities,
    ) -> Option<Vec<String>> {
        let inferred;
        let named = if let Some(name) = custom_llm_provider.filter(|name| !name.is_empty()) {
            name
        } else {
            inferred = inferred_provider(model, self.resolution)?;
            inferred.slug()
        };
        self.dispatch(named, model, base_model, catalog)
    }

    fn dispatch(
        &self,
        named: &str,
        model: &str,
        base_model: Option<&str>,
        catalog: &CatalogCapabilities,
    ) -> Option<Vec<String>> {
        let sources = Sources {
            resolution: self.resolution,
            cost_map: self.cost_map,
            hf: HfConfigClient {
                client: NoHfConfig,
                base_url: HF_CONFIG_BASE_URL.to_owned(),
            },
            providers: Catalog::new(),
        };
        let selection = match known(named) {
            Some(id) => self.selected(id, model, base_model, catalog)?,
            None => Selection::Fallback,
        };
        let (config_family, config_provider, joined_base) = match selection {
            Selection::Config(selected, tag) => (family(tag), <&str>::from(selected), base_model),
            // the per-provider branches answer without the base model join
            Selection::Fallback => (
                branch(named, model, self.resolution.custom_providers)?,
                named,
                None,
            ),
        };
        let lookup = Lookup {
            family: config_family,
            provider: config_provider,
            sources: &sources,
            catalog,
        };
        joined(&lookup, model, joined_base)
    }

    // ProviderConfigManager.get_provider_chat_config as B2230 ported it, with the facts its rows read.
    fn selected(
        &self,
        provider: ProviderId,
        model: &str,
        base_model: Option<&str>,
        catalog: &CatalogCapabilities,
    ) -> Option<Selection> {
        let bedrock_base = get_bedrock_base_model(model);
        // only the Bedrock row reads these facts, and its route needs the cost map rows
        let bedrock = if provider == ProviderId::Bedrock {
            bedrock::facts(self.cost_map, model, &bedrock_base)?
        } else {
            BedrockFacts {
                route: BedrockRoute::Invoke,
                invoke_provider: None,
                base_model: &bedrock_base,
            }
        };
        let mistral: Vec<String> = self.cost_map.vertex.mistral.iter().cloned().collect();
        let ai21: Vec<String> = self.cost_map.vertex.ai21.iter().cloned().collect();
        let request = ChatConfigRequest {
            model,
            provider,
            base_model,
            families: &Probe { catalog },
            bedrock,
            vertex: VertexModelLists {
                mistral_models: &mistral,
                ai21_models: &ai21,
            },
            json_providers: &DescriptorProjection {
                registry: &self.resolution.registry,
            },
        };
        let selected =
            select_chat_config(&request, &mut ProviderConfigTable { rows: None }).ok()?;
        Some(selected.map_or(Selection::Fallback, |config| {
            Selection::Config(provider, config.tag)
        }))
    }
}

impl SupportedParameterSource for ChatParams<'_, '_> {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        Ok(self.supported(model, custom_llm_provider, None))
    }
}

// get_provider_chat_config's answer: a config, or none, which sends the lookup down the per-provider branches.
enum Selection {
    Config(ProviderId, ChatConfigTag),
    Fallback,
}

// LiteLLM looks the whole name up among its providers, then the head before a slash.
fn known(named: &str) -> Option<ProviderId> {
    named.parse().ok().or_else(|| {
        let (head, _) = named.split_once('/')?;
        head.parse().ok()
    })
}

// The config's list for the model, then the names its list for a differing base model hint adds, as dict.fromkeys joins them.
fn joined(lookup: &Lookup<'_>, model: &str, base_model: Option<&str>) -> Option<Vec<String>> {
    // Without live metadata or HF reads every list finishes on its first poll.
    let mut listed = names(lookup, model).now_or_never().flatten()?;
    if let Some(base) = base_model.filter(|base| !base.is_empty() && *base != model) {
        listed.extend(names(lookup, base).now_or_never().flatten()?);
        let mut seen = BTreeSet::new();
        listed.retain(|name| seen.insert(name.clone()));
    }
    Some(listed)
}

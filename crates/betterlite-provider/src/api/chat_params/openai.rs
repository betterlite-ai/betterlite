use std::collections::{BTreeMap, BTreeSet};

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_models::capabilities::CapabilityFields;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::lookup::capabilities::{CapabilityFlag, CapabilityView};
use betterlite_models::model_catalog_keys::{
    EntryProvider, ModelCostKeys, PotentialModelNames, check_provider_match,
};
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, PotentialNamesInput, potential_model_names,
};
use betterlite_models::params::CallType;
use betterlite_models::params::capabilities::{
    CapabilityQuery, ModelProjection, OpenAiCapability, OpenAiConfigTag, ParameterCapabilities,
    supported_parameters,
};
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use indexmap::IndexMap;
use serde_json::value::RawValue;

const OPENAI: &str = "openai";

pub(super) fn catalog(resolution: &ResolutionContext<'_>) -> CatalogCapabilities {
    let completion = CompletionCatalog::new(resolution.catalog);
    CatalogCapabilities {
        chat_models: completion.chat_models,
        text_models: completion.text_models,
    }
}

// OpenAIGPTConfig and its o-series, gpt-5 and unknown-model configs, gated by the flags the cost map declares
pub(super) fn parameters(
    resolution: &ResolutionContext<'_>,
    cost_map: &ModelCostMap,
    catalog: &CatalogCapabilities,
    config: OpenAiConfigTag,
    model: &str,
) -> Option<Vec<&'static str>> {
    let capabilities = capabilities(resolution, cost_map, model, catalog, config);
    let query = CapabilityQuery {
        provider: ProviderId::Openai,
        call_type: CallType::ChatCompletion,
        config,
        model: ModelProjection {
            model,
            capabilities: &capabilities,
        },
        base_model: None,
    };
    match supported_parameters(&query) {
        ParameterCapabilities::Listed(names) => Some(names),
        ParameterCapabilities::Absent => None,
    }
}

// LiteLLM's supports_* helpers read the model_cost entry under provider/model before the bare name
fn capabilities(
    resolution: &ResolutionContext<'_>,
    cost_map: &ModelCostMap,
    model: &str,
    listed: &CatalogCapabilities,
    config: OpenAiConfigTag,
) -> BTreeSet<OpenAiCapability> {
    let mut capabilities = BTreeSet::new();
    if listed.is_catalog_model(model) {
        capabilities.insert(OpenAiCapability::CatalogModel);
    }
    // O-series asks get_llm_provider again without the config's declared provider.
    let resolved = if config == OpenAiConfigTag::OSeries {
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(&request, resolution).ok()
    } else {
        None
    };
    let (name, provider) = resolved.as_ref().map_or((model, OPENAI), |target| {
        (target.model.as_str(), target.provider.slug())
    });
    let names = potential_model_names(&PotentialNamesInput {
        model: name,
        custom_llm_provider: Some(provider),
        resolution,
        normalizers: name_normalizers(),
    });
    let (matched, bare) = capability_entries(&cost_map.entries, name, &names, Some(provider));
    capabilities.extend(entry_capabilities(matched.as_ref(), bare.as_ref()));
    capabilities
}

pub(super) fn entry_capabilities(
    matched: Option<&CapabilityFields>,
    bare: Option<&CapabilityFields>,
) -> BTreeSet<OpenAiCapability> {
    let mut capabilities = BTreeSet::new();
    let matched_view = matched.map(CapabilityView::from_fields);
    let bare_view = bare.map(CapabilityView::from_fields);
    let flags = matched_view
        .unwrap_or_default()
        .or(bare_view.unwrap_or_default());
    for (flag, capability) in [
        (
            CapabilityFlag::FunctionCalling,
            OpenAiCapability::FunctionCalling,
        ),
        (CapabilityFlag::ToolChoice, OpenAiCapability::ToolChoice),
        (
            CapabilityFlag::ResponseSchema,
            OpenAiCapability::ResponseSchema,
        ),
    ] {
        if flags.get(flag) == Some(true) {
            capabilities.insert(capability);
        }
    }
    let matched_parallel = matched.and_then(|fields| fields.tooling.supports_parallel_calls);
    let bare_parallel = bare.and_then(|fields| fields.tooling.supports_parallel_calls);
    if matched_parallel.or(bare_parallel) == Some(true) {
        capabilities.insert(OpenAiCapability::ParallelToolCalls);
    }
    let matched_none = matched.and_then(|fields| fields.reasoning.supports_none_reasoning_effort);
    let bare_none = bare.and_then(|fields| fields.reasoning.supports_none_reasoning_effort);
    if matched_none.or(bare_none) == Some(true) {
        capabilities.insert(OpenAiCapability::NoneReasoningEffort);
    }
    capabilities
}

// the exact-entry ladder _get_model_info_helper walks, and the bare twin it falls back to
pub(super) fn capability_entries(
    entries: &IndexMap<String, Box<RawValue>>,
    model: &str,
    names: &PotentialModelNames,
    provider: Option<&str>,
) -> (Option<CapabilityFields>, Option<CapabilityFields>) {
    let mut keys = ModelCostKeys::default();
    let ladder = [
        &names.combined_model_name,
        model,
        &names.split_model,
        &names.combined_stripped_model_name,
        &names.stripped_model_name,
        &names.provider_prefixed_model_name,
    ];
    let matched = ladder.into_iter().find_map(|candidate| {
        let key = keys.get_model_cost_key(entries, candidate)?;
        let raw = entries.get(&key)?;
        if !provider_matches(raw, provider) {
            return None;
        }
        // Registered entries can have null metadata lists alongside valid capability flags.
        serde_json::from_str(raw.get()).ok()
    });
    let bare = keys
        .get_model_cost_key(entries, &names.split_model)
        .and_then(|key| entries.get(&key))
        .and_then(|raw| serde_json::from_str(raw.get()).ok());
    (matched, bare)
}

// LiteLLM's provider check treats a missing or null litellm_provider as a wildcard
pub(super) fn provider_matches(raw: &RawValue, provider: Option<&str>) -> bool {
    let Ok(fields) = serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(raw.get()) else {
        return false;
    };
    let entry_provider =
        fields
            .get("litellm_provider")
            .map_or(EntryProvider::Unconstrained, |value| {
                serde_json::from_str::<Option<&str>>(value.get())
                    .map_or(EntryProvider::NotText, |name| {
                        name.map_or(EntryProvider::Unconstrained, EntryProvider::Text)
                    })
            });
    check_provider_match(entry_provider, provider).unwrap_or(false)
}

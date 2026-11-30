use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_models::entry::ModelFields;
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::lookup::capabilities::{CapabilityFlag, CapabilityView};
use betterlite_models::model_catalog_keys::{
    EntryProvider, ModelCostKeys, PotentialModelNames, check_provider_match,
};
use betterlite_models::model_metadata_resolution::names::PotentialNamesInput;
use betterlite_models::model_metadata_resolution::names::potential_model_names;
use betterlite_models::params::CallType;
use betterlite_models::params::capabilities::{
    CapabilityQuery, ModelProjection, OpenAiCapability, OpenAiConfigTag, ParameterCapabilities,
    supported_parameters,
};
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionRequest, resolve,
};
use betterlite_openai::openai_base_config::{CatalogCapabilities, ModelFamily, model_family};
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::UtilityRouteError;
use super::error_response;
use super::metadata::MetadataState;
use super::token_count::resolve_group;
use crate::state::ServerState;

#[derive(Deserialize)]
pub(super) struct SupportedParamsQuery {
    model: String,
}

#[derive(Serialize)]
struct SupportedParamsBody {
    supported_openai_params: Option<Vec<String>>,
}

pub(super) async fn supported_openai_params_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<SupportedParamsQuery>,
) -> Response {
    match lookup(&state, &query.model) {
        Ok(params) => Json(SupportedParamsBody {
            supported_openai_params: params,
        })
        .into_response(),
        Err(error) => error_response(error),
    }
}

// LiteLLM's supported_openai_params route: the group's first litellm model, then B175's lookup
pub(super) fn lookup(
    state: &ServerState,
    model: &str,
) -> Result<Option<Vec<String>>, UtilityRouteError> {
    let group = resolve_group(&state.config, model);
    let target = state
        .config
        .model_list
        .iter()
        .find(|deployment| deployment.model_name == group)
        .and_then(|deployment| deployment.litellm_params.model.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| model.to_owned());
    let metadata = MetadataState::build(&state.config, Arc::clone(&state.executor.bundled_catalog))
        .map_err(|_error| could_not_map(model))?;
    let resolution = metadata.resolution();
    let (litellm_model, provider) = match authenticating_provider(Some(&target), None) {
        Some(declared) => {
            let prefix = <&'static str>::from(declared);
            let stripped = target
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('/'))
                .map_or_else(|| target.clone(), str::to_owned);
            (stripped, String::from(prefix))
        }
        None => {
            let request = ResolutionRequest {
                model: &target,
                custom_llm_provider: None,
                api_base: None,
                api_key: None,
            };
            let resolved = resolve(&request, &resolution).map_err(|_error| could_not_map(model))?;
            (resolved.model, resolved.provider.slug().to_owned())
        }
    };
    Ok(supported_openai_params(
        &metadata,
        &litellm_model,
        Some(&provider),
    ))
}

fn could_not_map(model: &str) -> UtilityRouteError {
    UtilityRouteError::Nested {
        status: StatusCode::BAD_REQUEST,
        message: format!("Could not map model={model}"),
    }
}

// B175's get_supported_openai_params for the provider a caller names
pub(super) fn supported_openai_params(
    metadata: &MetadataState,
    model: &str,
    provider: Option<&str>,
) -> Option<Vec<String>> {
    let resolution = metadata.resolution();
    if !is_openai_model(&resolution, model, provider) {
        return None;
    }
    let completion = CompletionCatalog::new(&metadata.catalog);
    let catalog = CatalogCapabilities {
        chat_models: completion.chat_models,
        text_models: completion.text_models,
    };
    let capabilities = openai_capabilities(metadata, &resolution, model, provider, &catalog);
    let query = CapabilityQuery {
        provider: ProviderId::Openai,
        call_type: CallType::ChatCompletion,
        config: config_tag(model, &catalog),
        model: ModelProjection {
            model,
            capabilities: &capabilities,
        },
        base_model: None,
    };
    match supported_parameters(&query) {
        ParameterCapabilities::Listed(names) => {
            Some(names.into_iter().map(str::to_owned).collect())
        }
        ParameterCapabilities::Absent => None,
    }
}

fn is_openai_model(
    resolution: &ResolutionContext<'_>,
    model: &str,
    provider: Option<&str>,
) -> bool {
    let request = ResolutionRequest {
        model,
        custom_llm_provider: provider,
        api_base: None,
        api_key: None,
    };
    resolve(&request, resolution)
        .is_ok_and(|resolved| resolved.provider == ProviderIdentity::Known(ProviderId::Openai))
}

// LiteLLM picks the OpenAI config by family before it reads the parameter list
fn config_tag(model: &str, catalog: &CatalogCapabilities) -> OpenAiConfigTag {
    match model_family(model, catalog) {
        ModelFamily::OSeries => OpenAiConfigTag::OSeries,
        ModelFamily::GptReasoning => OpenAiConfigTag::Gpt5,
        ModelFamily::Audio | ModelFamily::Gpt => OpenAiConfigTag::Gpt,
        ModelFamily::Unknown => OpenAiConfigTag::UnknownModel,
    }
}

// LiteLLM's supports_* helpers read the model_cost entry under provider/model before the bare name
fn openai_capabilities(
    metadata: &MetadataState,
    resolution: &ResolutionContext<'_>,
    model: &str,
    provider: Option<&str>,
    listed: &CatalogCapabilities,
) -> BTreeSet<OpenAiCapability> {
    let mut capabilities = BTreeSet::new();
    if listed.is_catalog_model(model) {
        capabilities.insert(OpenAiCapability::CatalogModel);
    }
    let names = potential_model_names(&PotentialNamesInput {
        model,
        custom_llm_provider: Some(provider.unwrap_or("openai")),
        resolution,
        normalizers: name_normalizers(),
    });
    let (matched, bare) = capability_entries(
        &metadata.cost_map.entries,
        model,
        &names,
        names.custom_llm_provider.as_deref(),
    );
    capabilities.extend(entry_capabilities(matched.as_ref(), bare.as_ref()));
    capabilities
}

fn entry_capabilities(
    matched: Option<&ModelFields>,
    bare: Option<&ModelFields>,
) -> BTreeSet<OpenAiCapability> {
    let mut capabilities = BTreeSet::new();
    let matched_view = matched.map(|fields| CapabilityView::from_fields(&fields.capabilities));
    let bare_view = bare.map(|fields| CapabilityView::from_fields(&fields.capabilities));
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
    let matched_parallel =
        matched.and_then(|fields| fields.capabilities.tooling.supports_parallel_calls);
    let bare_parallel = bare.and_then(|fields| fields.capabilities.tooling.supports_parallel_calls);
    if matched_parallel.or(bare_parallel) == Some(true) {
        capabilities.insert(OpenAiCapability::ParallelToolCalls);
    }
    let matched_none =
        matched.and_then(|fields| fields.capabilities.reasoning.supports_none_reasoning_effort);
    let bare_none =
        bare.and_then(|fields| fields.capabilities.reasoning.supports_none_reasoning_effort);
    if matched_none.or(bare_none) == Some(true) {
        capabilities.insert(OpenAiCapability::NoneReasoningEffort);
    }
    capabilities
}

// the exact-entry ladder _get_model_info_helper walks, and the bare twin it falls back to
fn capability_entries(
    entries: &IndexMap<String, Box<RawValue>>,
    model: &str,
    names: &PotentialModelNames,
    provider: Option<&str>,
) -> (Option<ModelFields>, Option<ModelFields>) {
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
        ModelFields::parse(raw).ok().map(|parsed| parsed.0)
    });
    let bare = keys
        .get_model_cost_key(entries, &names.split_model)
        .and_then(|key| entries.get(&key))
        .and_then(|raw| ModelFields::parse(raw).ok())
        .map(|parsed| parsed.0);
    (matched, bare)
}

// LiteLLM's provider check treats a missing or null litellm_provider as a wildcard
fn provider_matches(raw: &RawValue, provider: Option<&str>) -> bool {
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

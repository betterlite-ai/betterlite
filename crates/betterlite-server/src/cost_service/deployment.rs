use std::sync::Arc;

use betterlite_bedrock::mantle_inputs::region::resolve_region;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::cost::recording::identity::resolve_vertex_location;
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest as Bill, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::model_registration::{JsonObject, merge::update_dictionary};
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::ptu_pricing::{PtuModelInfo, spillover::is_spilled_over_ptu_request};
use betterlite_models::tool_signals::kwargs::{get_file_search_tool_call, get_web_search_options};
use betterlite_models::{decisions::Json, model_metadata_resolution::names::ModelCostMap};
use betterlite_models::{price_lookup::PriceLookup as _, tiered_pricing::Scalar};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::{DataResidency, infer_openai_data_residency};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::value::to_raw_value;

use super::{CostService, NeverCounts, Policies, calculation::ServiceCost};
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::state::ServerState;

pub(crate) async fn calculate(state: &ServerState, slot: usize, bill: Bill<'_>) -> Option<Decimal> {
    let shared = state.cost_service.service.as_ref().ok()?;
    let deployment = state.executor.deployments.get(slot)?;
    let overlay = pricing_for(state, deployment, slot)
        .filter(|prices| !spillover(state, prices, bill.response))
        .as_ref()
        .map(|row| deployment_service(state, shared, &deployment.model_id, row))
        .transpose()
        .inspect_err(|error| tracing::warn!(%error, "cannot build deployment cost lookup"))
        .ok()?;
    let service = overlay.as_ref().unwrap_or(shared);
    let counter = &NeverCounts;
    let ports = ServiceCost { service, counter };
    let sections = &state.config.sections;
    let params = &sections.vertex_embedding_dispatch.deployments.get(slot)?.0;
    let info = sections.model_info_v1.deployments.get(slot);
    let base = text(params.get("base_model")).or_else(|| info?.base_model.as_deref());
    let provider = bill.custom_llm_provider;
    let residency = infer_openai_data_residency(provider, Some(&deployment.api_base));
    let catalog = service.lookup.resolution().catalog;
    let regions = CatalogRegions { catalog };
    let vertex = &sections.vertex_credential_sources;
    let sources = [bill.optional_params, params];
    let location = resolve_vertex_location(provider, sources, bill.model, vertex, &regions);
    let region = mantle_region(state, slot, &bill);
    let request = Bill {
        base_model: base,
        custom_pricing: overlay.is_some(),
        data_residency: residency.map(|value| match value {
            DataResidency::Eu => "eu",
            DataResidency::Us => "us",
        }),
        vertex_location: location.as_deref(),
        region_name: region.as_deref(),
        ..bill
    };
    Some(ports.calculate(&request).await.ok()?.amount)
}

pub(crate) const fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(name)) => Some(name.as_str()),
        _ => None,
    }
}

fn mantle_region(state: &ServerState, slot: usize, bill: &Bill<'_>) -> Option<String> {
    if bill.custom_llm_provider != Some("bedrock_mantle") {
        return None;
    }
    let sections = &state.config.sections;
    let aws = sections.bedrock_settings.deployments.get(slot)?;
    let params = &sections.vertex_embedding_dispatch.deployments.get(slot)?.0;
    let fields = bill.logging.params.unwrap_or(bill.optional_params);
    let region = text(fields.get("aws_region_name")).or(aws.region_name.as_deref());
    let endpoint = text(fields.get("api_base").or_else(|| params.get("api_base")));
    resolve_region(region, endpoint, &attempt_mantle(state)).ok()
}

fn spillover(server: &ServerState, prices: &JsonObject, view: &ResponseView<'_>) -> bool {
    if let ResponseView::Typed(reply) = view
        && let Some(hidden) = reply.hidden_params
        && let Some(headers) = hidden.get("additional_headers")
        && let Ok(additional) = transcode(headers)
        && let Ok(record) = transcode::<_, PriceRecord>(prices)
    {
        return is_spilled_over_ptu_request(
            &PtuModelInfo::from(&record),
            None,
            Some(&additional),
            load_ptu_cost_flag(&server.shared.secrets, &server.shared.environment),
        );
    }
    false
}

// The router also registers model_info prices and inherited cache, tier and output rates.
fn pricing_for(server: &ServerState, picked: &ChatDeployment, index: usize) -> Option<JsonObject> {
    let service = server.cost_service.service.as_ref().ok()?;
    let builtin = server.shared.model_cost.load();
    let key = |name: &str| registration_key(&service.lookup, &builtin.cost_map, name);
    if let Some(active) = server.shared.router_views.handle.get()
        && let Some(listed) = server.config.model_list.get(index)
    {
        let catalog = active.catalog_snapshot();
        let explicit = listed.model_info.id.as_ref();
        if let Some(live) = explicit.map_or(Some(&index), |id| catalog.id_index.get(id))
            && let Some(spec) = catalog.models.get(*live)
            && let Some(id) = spec.id()
            && catalog.id_index.get(id) == Some(live)
            && spec.model_name == picked.model_group
            && litellm_model(spec) == picked.litellm_model
            && (takes_custom_pricing(&spec.litellm_params)
                || takes_custom_pricing(&spec.model_info)
                || spec.model_info.contains_key("off_peak_pricing"))
            && let Some(raw) = active.cost_map_snapshot().entries.get(&key(id))
        {
            return serde_json::from_str(raw.get()).ok();
        }
    }
    let prices = &server.config.sections.deployment_pricing_params;
    let info = server.config.sections.quality_router.deployments.get(index);
    let row = prices.configured_prices(index, info.and_then(|entry| entry.input_cost_per_token))?;
    let rates: JsonObject = transcode(&row)
        .inspect_err(|error| tracing::warn!(%error, "invalid deployment prices"))
        .ok()?;
    if row.inherits_base_rates()
        && let Some(raw) = builtin.cost_map.entries.get(&key(&picked.litellm_model))
    {
        let mut backend: JsonObject = serde_json::from_str(raw.get()).ok()?;
        backend.extend(rates);
        return Some(backend);
    }
    (!rates.is_empty()).then_some(rates)
}

// A provider-prefixed alias can resolve to a different registration key.
pub(super) fn registration_key(lookup: &CatalogLookup, map: &ModelCostMap, id: &str) -> String {
    if !map.entries.contains_key(id)
        && let Some(mut info) = lookup.effective_model_info(id, None)
        && let Some(Scalar::Text(key)) = info.remove("key")
        && map.entries.contains_key(&key)
    {
        return key;
    }
    id.to_owned()
}

pub(super) fn deployment_lookup(
    server: &ServerState,
    shared: &CostService<ProviderFormulas>,
    id: &str,
    rates: &JsonObject,
) -> Result<CatalogLookup, PortFailure> {
    let snapshot = server.shared.model_cost.load();
    let catalog = &snapshot.cost_map.entries;
    let key = registration_key(&shared.lookup, &snapshot.cost_map, id);
    let source = catalog.get(&key).map_or("{}", |row| row.get());
    let mut entry = serde_json::from_str(source)?;
    update_dictionary(&mut entry, rates);
    let raw = to_raw_value(&entry)?;
    let mut entries = IndexMap::from([(key.as_str(), raw.as_ref())]);
    for (name, price) in catalog {
        entries.entry(name.as_str()).or_insert(price.as_ref());
    }
    let bytes = serde_json::to_vec(&entries)?;
    let defaults = shared.lookup.resolution();
    let settings = LookupSettings {
        known_model_names: defaults.known_model_names.clone(),
        custom_providers: defaults.custom_providers.clone(),
        environment: defaults.environment.clone(),
        policies: defaults.policies,
        globals: defaults.globals,
        normalizers: name_normalizers(),
    };
    let models = Arc::clone(&snapshot.catalog);
    Ok(CatalogLookup::new(&bytes, models, settings)?)
}

fn deployment_service(
    server: &ServerState,
    shared: &CostService<ProviderFormulas>,
    id: &str,
    rates: &JsonObject,
) -> Result<CostService<ProviderFormulas>, PortFailure> {
    Ok(CostService::new(
        deployment_lookup(server, shared, id, rates)?,
        &server.config.sections.cost_adjustments,
        Policies::native(),
        shared.database.clone(),
        Arc::clone(&shared.overrides),
    )?)
}

pub(crate) const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";

// Pricing reads requested options and the tool calls that actually completed from different objects.
pub(crate) struct CostInputs<'reply> {
    params: JsonObject,
    tools: JsonObject,
    body: Json,
    view: ResponseView<'reply>,
}

impl<'reply> CostInputs<'reply> {
    pub(crate) fn new(params: JsonObject, body: Json, view: ResponseView<'reply>) -> Self {
        let mut tools = JsonObject::new();
        if let Ok(Some(web)) = get_web_search_options(&params) {
            tools.insert("web_search_options".to_owned(), Json::Object(web.fields));
        }
        if let Ok(Some(file)) = get_file_search_tool_call(&params) {
            tools.insert("file_search".to_owned(), Json::Object(file.fields));
        }
        Self {
            params,
            tools,
            body,
            view,
        }
    }
}

pub(crate) fn cost_request<'call>(
    deployment: &'call ChatDeployment,
    hidden: &'call JsonObject,
    inputs: &'call CostInputs<'_>,
    empty: &'call JsonObject,
    call_type: CallType,
) -> Bill<'call> {
    let model = deployment.litellm_model.as_str();
    // A replay resets optional parameters but keeps the original tool settings.
    let replay = matches!(hidden.get("cache_hit"), Some(Json::Bool(true)));
    Bill {
        model,
        // LiteLLM prices the replay for the header before recording the cache hit for spend.
        cache_hit: Some(false),
        custom_llm_provider: text(hidden.get(CUSTOM_LLM_PROVIDER)),
        base_model: None,
        call_type: <&str>::from(call_type),
        optional_params: if replay { empty } else { &inputs.params },
        custom_pricing: false,
        prompt: "",
        standard_built_in_tools_params: &inputs.tools,
        router_model_id: Some(&deployment.model_id),
        data_residency: None,
        vertex_location: None,
        region_name: None,
        body: Some(&inputs.body),
        logging: LoggingView {
            model: Some(model),
            params: Some(&inputs.params),
            timing: None,
        },
        response: &inputs.view,
    }
}

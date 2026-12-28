use std::sync::Arc;

use betterlite_bedrock::mantle_inputs::cost_region::MantleRegions;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings};
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::identity::{resolve_mantle_region, resolve_vertex_location};
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::model_registration::{JsonObject, merge::update_dictionary};
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::ptu_pricing::PtuModelInfo;
use betterlite_models::ptu_pricing::spillover::is_spilled_over_ptu_request;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::tool_signals::kwargs::{get_file_search_tool_call, get_web_search_options};
use betterlite_models::{decisions::Json, model_metadata_resolution::names::ModelCostMap};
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

pub(crate) struct Bill<'reply> {
    pub(crate) params: &'reply JsonObject,
    pub(crate) body: &'reply Json,
    pub(crate) view: TypedResponse<'reply>,
    pub(crate) call_type: CallType,
    pub(crate) provider: Option<&'reply str>,
    pub(crate) replay: bool,
}

pub(crate) async fn calculate(
    server: &ServerState,
    slot: usize,
    bill: Bill<'_>,
) -> Option<Decimal> {
    let service = server.cost_service.service.as_ref().ok()?;
    let deployment = server.executor.deployments.get(slot)?;
    let rates = pricing_for(server, deployment, slot)
        .filter(|prices| !spillover(server, prices, bill.view.hidden_params));
    let scoped = rates
        .as_ref()
        .map(|row| deployment_service(server, service, &deployment.model_id, row))
        .transpose()
        .inspect_err(|error| tracing::warn!(%error, "cannot build deployment cost lookup"))
        .ok()?;
    let ports = ServiceCost {
        service: scoped.as_ref().unwrap_or(service),
        counter: &NeverCounts,
    };
    let context = model_context(server, slot, &bill, &service.lookup)?;
    let empty = JsonObject::new();
    let model = deployment.litellm_model.as_str();
    let request = CostRequest {
        model,
        cache_hit: Some(false),
        custom_llm_provider: bill.provider,
        base_model: context.base,
        call_type: <&str>::from(bill.call_type),
        optional_params: if bill.replay { &empty } else { bill.params },
        custom_pricing: rates.is_some(),
        prompt: "",
        standard_built_in_tools_params: &tool_settings(bill.params),
        router_model_id: Some(&deployment.model_id),
        data_residency: context.residency,
        vertex_location: context.vertex.as_deref(),
        region_name: context.mantle.as_deref(),
        body: Some(bill.body),
        logging: LoggingView {
            model: Some(model),
            params: Some(bill.params),
            timing: None,
        },
        response: &ResponseView::Typed(bill.view),
    };
    Some(ports.calculate(&request).await.ok()?.amount)
}

struct ModelContext<'config> {
    base: Option<&'config str>,
    residency: Option<&'static str>,
    vertex: Option<String>,
    mantle: Option<String>,
}

fn model_context<'config>(
    server: &'config ServerState,
    slot: usize,
    bill: &Bill<'_>,
    lookup: &CatalogLookup,
) -> Option<ModelContext<'config>> {
    let sections = &server.config.sections;
    let deployment = server.executor.deployments.get(slot)?;
    let params = &sections.vertex_embedding_dispatch.deployments.get(slot)?.0;
    let info = sections.model_info_v1.deployments.get(slot);
    let catalog = CatalogRegions {
        catalog: lookup.resolution().catalog,
    };
    let globals = attempt_mantle(server);
    let regions = MantleRegions { globals: &globals };
    let residency = infer_openai_data_residency(bill.provider, Some(&deployment.api_base));
    Some(ModelContext {
        base: if let Some(Json::Text(model)) = params.get("base_model") {
            Some(model)
        } else {
            info.and_then(|row| row.base_model.as_deref())
        },
        residency: residency.map(|value| match value {
            DataResidency::Eu => "eu",
            DataResidency::Us => "us",
        }),
        vertex: resolve_vertex_location(
            bill.provider,
            [bill.params, params],
            &deployment.litellm_model,
            &sections.vertex_credential_sources,
            &catalog,
        ),
        mantle: resolve_mantle_region(bill.provider, bill.params, &regions).ok()?,
    })
}

fn spillover(server: &ServerState, prices: &JsonObject, hidden: Option<&JsonObject>) -> bool {
    let Some(headers) = hidden.and_then(|fields| fields.get("additional_headers")) else {
        return false;
    };
    let Ok(additional) = transcode(headers) else {
        return false;
    };
    let Ok(record) = transcode::<_, PriceRecord>(prices) else {
        return false;
    };
    is_spilled_over_ptu_request(
        &PtuModelInfo::from(&record),
        None,
        Some(&additional),
        load_ptu_cost_flag(&server.shared.secrets, &server.shared.environment),
    )
}

pub(super) fn tool_settings(params: &JsonObject) -> JsonObject {
    let mut tools = JsonObject::new();
    if let Ok(Some(web)) = get_web_search_options(params) {
        tools.insert("web_search_options".to_owned(), Json::Object(web.fields));
    }
    if let Ok(Some(file)) = get_file_search_tool_call(params) {
        tools.insert("file_search".to_owned(), Json::Object(file.fields));
    }
    tools
}

// The router also registers model_info prices and inherited cache, tier and output rates.
fn pricing_for(server: &ServerState, picked: &ChatDeployment, index: usize) -> Option<JsonObject> {
    let service = server.cost_service.service.as_ref().ok()?;
    let builtin = server.shared.model_cost.load();
    let key = |name: &str| registration_key(&service.lookup, &builtin.cost_map, name);
    let router = server.shared.router_views.handle.get();
    let snapshot = router.as_ref().map(|active| active.catalog_snapshot());
    if let (Some(active), Some(catalog)) = (router, snapshot)
        && let Some(listed) = server.config.model_list.get(index)
        && let Some(live) = listed
            .model_info
            .id
            .as_ref()
            .map_or(Some(&index), |id| catalog.id_index.get(id))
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
    let sections = &server.config.sections;
    let prices = &sections.deployment_pricing_params;
    let info = sections.quality_router.deployments.get(index);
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
fn registration_key(lookup: &CatalogLookup, map: &ModelCostMap, id: &str) -> String {
    if !map.entries.contains_key(id)
        && let Some(mut info) = lookup.effective_model_info(id, None)
        && let Some(Scalar::Text(key)) = info.remove("key")
        && map.entries.contains_key(&key)
    {
        return key;
    }
    id.to_owned()
}

fn deployment_service(
    server: &ServerState,
    shared: &CostService<ProviderFormulas>,
    id: &str,
    rates: &JsonObject,
) -> Result<CostService<ProviderFormulas>, PortFailure> {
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
    Ok(CostService::new(
        CatalogLookup::new(&bytes, Arc::clone(&snapshot.catalog), settings)?,
        &server.config.sections.cost_adjustments,
        Policies::native(),
        shared.database.clone(),
        Arc::clone(&shared.overrides),
    )?)
}

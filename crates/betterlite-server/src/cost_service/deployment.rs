use std::sync::Arc;

use betterlite_bedrock::mantle_inputs::region::resolve_region;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LoadedLookup, LookupSettings};
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::cost::recording::breakdown::CalculatedCost;
use betterlite_core::cost::recording::identity::resolve_vertex_location;
use betterlite_core::cost::recording::{CostRequest as Bill, PortFailure};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::{JsonObject, merge::update_dictionary};
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::ptu_pricing::{PtuModelInfo, spillover::is_spilled_over_ptu_request};
use betterlite_models::tool_signals::kwargs::{get_file_search_tool_call, get_web_search_options};
use betterlite_models::{price_lookup::PriceLookup as _, tiered_pricing::Scalar};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::{DataResidency, infer_openai_data_residency};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use indexmap::IndexMap;
use serde_json::value::to_raw_value;

use super::view::ChargeView;
use super::{CostService, NeverCounts, Policies, calculation::ServiceCost};
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::state::ServerState;

pub(crate) async fn calculate(
    state: &ServerState,
    slot: usize,
    bill: Bill<'_>,
) -> Option<CalculatedCost> {
    let shared = state.cost_service.service.as_ref().ok()?;
    let deployment = state.executor.deployments.get(slot)?;
    let public = shared.charge_view();
    let overlay = pricing_for(state, deployment, slot, &public.lookup)
        .filter(|prices| !spillover(state, prices, bill.response))
        .as_ref()
        .map(|row| deployment_service(state, shared, &public.lookup, &deployment.model_id, row))
        .transpose()
        .inspect_err(|error| tracing::warn!(%error, "cannot build deployment cost lookup"))
        .ok()?;
    let service = overlay.as_ref().unwrap_or(shared);
    let view = overlay.as_ref().map_or(public, CostService::charge_view);
    let counter = &NeverCounts;
    let ports = ServiceCost { service, counter };
    let sections = &state.config.sections;
    let params = &sections.vertex_embedding_dispatch.deployments.get(slot)?.0;
    let info = sections.model_info_v1.deployments.get(slot);
    let base = text(params, "base_model").or_else(|| info?.base_model.as_deref());
    let provider = bill.custom_llm_provider;
    let residency = infer_openai_data_residency(provider, Some(&deployment.api_base));
    let region = mantle_region(state, slot, &bill);
    let request = Bill {
        base_model: base,
        custom_pricing: overlay.is_some(),
        data_residency: residency.map(|value| match value {
            DataResidency::Eu => "eu",
            DataResidency::Us => "us",
        }),
        region_name: region.as_deref(),
        ..bill
    };
    let vertex = &sections.vertex_credential_sources;
    regional_charge(ports, view, request, params, vertex).await
}

// Select the endpoint before starting the async charge, retaining its exact pricing view.
pub(super) fn regional_charge<'call>(
    ports: ServiceCost<'call>,
    view: ChargeView<'call>,
    bill: Bill<'call>,
    params: &JsonObject,
    vertex: &VertexSettings,
) -> impl Future<Output = Option<CalculatedCost>> + use<'call> {
    let regions = CatalogRegions {
        catalog: &view.lookup.snapshot.catalog,
    };
    let sources = [bill.optional_params, params];
    let provider = bill.custom_llm_provider;
    let location = resolve_vertex_location(provider, sources, bill.model, vertex, &regions);
    async move {
        let request = Bill {
            vertex_location: location.as_deref(),
            ..bill
        };
        ports.calculate_with_view(&request, view).await.ok()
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
    let region = text(fields, "aws_region_name").or(aws.region_name.as_deref());
    let endpoint = match fields.get("api_base") {
        Some(Json::Text(name)) => Some(name.as_str()),
        None => text(params, "api_base"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    };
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

fn pricing_for(
    server: &ServerState,
    picked: &ChatDeployment,
    index: usize,
    lookup: &LoadedLookup<'_>,
) -> Option<JsonObject> {
    let builtin = &lookup.snapshot;
    let key = |name: &str| registration_key(lookup, name);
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
pub(super) fn registration_key(lookup: &LoadedLookup<'_>, id: &str) -> String {
    let map = &lookup.snapshot.cost_map;
    if !map.entries.contains_key(id)
        && let Some(mut info) = lookup.effective_model_info(id, None)
        && let Some(Scalar::Text(key)) = info.remove("key")
        && map.entries.contains_key(&key)
    {
        return key;
    }
    id.to_owned()
}

pub(super) fn deployment_service(
    server: &ServerState,
    shared: &CostService<ProviderFormulas>,
    lookup: &LoadedLookup<'_>,
    id: &str,
    rates: &JsonObject,
) -> Result<CostService<ProviderFormulas>, PortFailure> {
    let snapshot = &lookup.snapshot;
    let catalog = &snapshot.cost_map.entries;
    let key = registration_key(lookup, id);
    let mut entry = serde_json::from_str(catalog.get(&key).map_or("{}", |row| row.get()))?;
    update_dictionary(&mut entry, rates);
    // Config serializes Decimal as text. The nested schedule bypasses update_dictionary's scalar conversion.
    if let Some(Json::Object(schedule)) = entry.get_mut("off_peak_pricing") {
        for (field, rate) in schedule {
            if field.contains("cost")
                && let Json::Text(text) = rate
            {
                *rate = Json::Number(text.parse()?);
            }
        }
    }
    let raw = to_raw_value(&entry)?;
    let mut entries = IndexMap::from([(key.as_str(), raw.as_ref())]);
    for (name, price) in catalog {
        entries.entry(name.as_str()).or_insert(price.as_ref());
    }
    let bytes = serde_json::to_vec(&entries)?;
    let typed = ModelCatalog::parse(&bytes, UnknownFields::Warn)?;
    let defaults = shared.lookup.resolution(snapshot);
    let settings = LookupSettings {
        known_model_names: defaults.known_model_names.clone(),
        custom_providers: defaults.custom_providers.clone(),
        environment: defaults.environment.clone(),
        policies: defaults.policies,
        globals: defaults.globals,
        normalizers: name_normalizers(),
    };
    Ok(CostService::new(
        CatalogLookup::new(&bytes, Arc::new(typed), settings)?,
        &server.config.sections.cost_adjustments,
        Policies::native(),
        shared.database.clone(),
        Arc::clone(&shared.overrides),
    )?)
}

pub(crate) const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";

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
    let replay = matches!(hidden.get("cache_hit"), Some(Json::Bool(true)));
    Bill {
        model,
        // LiteLLM prices the replay for the header before recording the cache hit for spend.
        cache_hit: Some(false),
        custom_llm_provider: text(hidden, CUSTOM_LLM_PROVIDER),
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

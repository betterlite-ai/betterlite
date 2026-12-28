use std::sync::Arc;

use betterlite_bedrock::mantle_inputs::region::resolve_region;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{ProviderPricePolicy, TokenPriceRequest};
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::cost::recording::identity::resolve_vertex_location;
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest as Bill, PortFailure};
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::ptu_pricing::{PtuModelInfo, spillover::is_spilled_over_ptu_request};
use betterlite_models::token_cost::{self, GenericCostRequest, GenericCostResult};
use betterlite_models::{cost_usage::CostUsage, token_cost::error::TokenCostError};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::{DataResidency, infer_openai_data_residency};
use betterlite_openai::xai_usage::{GenericTokenPricing, XaiUsage, cost_per_token};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use super::{CostService, NeverCounts, Policies, calculation::ServiceCost};
use crate::api::responses_routes::processing::{deployment_lookup, registration_key, text};
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::state::ServerState;

pub(super) struct XaiPricing<'call>(
    pub &'call CatalogLookup,
    pub &'call TimeZoneDatabase,
    pub DateTime<Utc>,
);

impl ProviderPricePolicy for XaiPricing<'_> {
    fn token_cost(&self, input: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
        // The prepared usage has already dropped the provider quote for custom pricing.
        let usage = XaiUsage {
            tokens: input.usage.clone(),
            cost: input.usage.numeric_extras.get("cost").copied(),
            cost_in_usd_ticks: None,
            server_side_tool_usage_details: None,
        };
        let delegate = XaiTokens(self, input);
        let (prompt_cost, completion_cost) = cost_per_token(&delegate, input.model, &usage)
            .map_err(|error| {
                tracing::warn!(%error, "xAI pricing failed");
                PolicyError::UnavailableAdapter(input.provider.to_owned())
            })?;
        Ok(GenericCostResult {
            prompt_cost,
            completion_cost,
        })
    }
}

struct XaiTokens<'call>(&'call XaiPricing<'call>, &'call TokenPriceRequest<'call>);

impl GenericTokenPricing for XaiTokens<'_> {
    fn generic_cost_per_token(
        &self,
        model: &str,
        provider: &str,
        usage: &CostUsage,
    ) -> Result<GenericCostResult, TokenCostError> {
        let Self(XaiPricing(lookup, database, moment), request) = self;
        let input = GenericCostRequest {
            model,
            custom_llm_provider: Some(provider),
            usage,
            prompt_extras: request.prompt_extras,
            supplied_pricing: None,
            service_tier: request.service_tier,
            data_residency: None,
            vertex_location: None,
            moment: *moment,
        };
        token_cost::generic_cost_per_token(&input, *lookup, database)
    }
}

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

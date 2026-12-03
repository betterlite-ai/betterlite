use std::collections::BTreeMap;

use crate::state::ServerState;
use crate::stream_usage_cost::StreamCostCalculator;
use betterlite_logging::fields::usage::Usage;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::token_cost::GenericCostRequest;
use betterlite_models::token_cost::generic_cost_per_token;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use chrono::Utc;
use rust_decimal::Decimal;

pub(super) struct GatewayStreamCosts {
    by_deployment: BTreeMap<String, Decimal>,
    by_model: BTreeMap<String, Decimal>,
}

impl GatewayStreamCosts {
    pub(super) fn new(state: &ServerState) -> Self {
        let mut costs = Self {
            by_deployment: BTreeMap::new(),
            by_model: BTreeMap::new(),
        };
        let Ok(service) = &state.cost_service.service else {
            return costs;
        };
        let calculator = CatalogStreamCostCalculator {
            lookup: &service.lookup,
            database: &service.database,
        };
        for deployment in &state.executor.deployments {
            let Some(cost) =
                calculator.completion_cost(&Usage::default(), &deployment.litellm_model, None)
            else {
                continue;
            };
            costs
                .by_deployment
                .insert(deployment.model_id.clone(), cost);
            costs.by_model.insert(deployment.model_group.clone(), cost);
        }
        costs
    }

    pub(super) fn for_call(&self, deployment_id: Option<&str>, model: &str) -> Option<Decimal> {
        deployment_id
            .and_then(|id| self.by_deployment.get(id))
            .or_else(|| self.by_model.get(model))
            .copied()
    }
}

struct CatalogStreamCostCalculator<'lookup> {
    lookup: &'lookup dyn PriceLookup,
    database: &'lookup jiff::tz::TimeZoneDatabase,
}

impl StreamCostCalculator for CatalogStreamCostCalculator<'_> {
    fn completion_cost(
        &self,
        usage: &Usage,
        model_name: &str,
        service_tier: Option<&str>,
    ) -> Option<Decimal> {
        let usage = CostUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            ..CostUsage::default()
        };
        let extras = PromptExtras::default();
        let request = GenericCostRequest {
            model: model_name,
            custom_llm_provider: None,
            usage: &usage,
            prompt_extras: &extras,
            supplied_pricing: None,
            service_tier,
            data_residency: None,
            vertex_location: None,
            moment: Utc::now(),
        };
        let cost = generic_cost_per_token(&request, self.lookup, self.database).ok()?;
        cost.prompt_cost.checked_add(cost.completion_cost)
    }
}

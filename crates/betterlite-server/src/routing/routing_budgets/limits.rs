use betterlite_config::sections::budget_windows::DeploymentBudgetConfig;
use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_router::budget_windows::budget::DeploymentLimits;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use rust_decimal::Decimal;

use crate::routing::budget_windows::{PeriodParser, deployment_limit};
use crate::state::ServerState;

// _init_deployment_budgets reads max_budget and budget_duration from a deployment's litellm_params
pub(super) fn spec_budget(spec: &DeploymentSpec) -> DeploymentBudgetConfig {
    let params = &spec.litellm_params;
    DeploymentBudgetConfig {
        max_budget: money(params.get("max_budget")),
        budget_duration: match params.get("budget_duration") {
            Some(Json::Text(text)) => Some(text.clone()),
            None | Some(Json::Null) => None,
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                tracing::warn!("a deployment's budget_duration is not a string; it has no budget");
                None
            }
        },
    }
}

// _deployment_has_budget_limits over a deployment added at runtime, parsed as model_list's litellm_params are
pub(super) fn spec_limits(spec: &DeploymentSpec, parser: PeriodParser<'_>) -> DeploymentLimits {
    let budget = spec_budget(spec);
    let model_id = spec.id();
    deployment_limit(model_id, &budget, "litellm_params", parser).unwrap_or_else(|error| {
        tracing::warn!(%error, model_id, "a deployment's budget_duration does not parse; it has no budget");
        DeploymentLimits {
            model_id: model_id.map(str::to_owned),
            max_budget: budget.max_budget,
            period: None,
        }
    })
}

// LiteLLM_Params.max_budget is a float, so a number or numeric text is a limit and anything else is none
fn money(value: Option<&Json>) -> Option<Decimal> {
    let parsed = match value? {
        Json::Number(number) => parse_decimal_lexeme(&number.to_string()).ok(),
        Json::Text(text) => parse_decimal_lexeme(text.trim()).ok(),
        Json::Null => return None,
        Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    };
    if parsed.is_none() {
        tracing::warn!("a deployment's max_budget is not a number; it has no budget");
    }
    parsed
}

// _init_deployment_budgets over the router's published model list: every deployment with an id, a limit and a duration
pub(super) fn catalog_limits(
    state: &ServerState,
    parser: PeriodParser<'_>,
) -> Vec<DeploymentLimits> {
    let Some(router) = state.shared.router.get() else {
        return Vec::new();
    };
    router
        .catalog_snapshot()
        .models
        .iter()
        .map(|spec| spec_limits(spec, parser))
        .collect()
}

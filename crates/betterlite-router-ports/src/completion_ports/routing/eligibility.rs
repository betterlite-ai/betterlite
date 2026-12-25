use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::prompt_affinity::json::messages_json;
use betterlite_router::router_core::pipeline::{Resolved, healthy};
use betterlite_router::router_core::route::{RouteContext, RouteKind, RouteRequest};
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_sdk::router_completion::types::{RouterError, Selection};

use super::RoutingAdapter;
use crate::completion_ports::error_classes::selection_error;
use crate::completion_ports::routing_helpers;

// ComplexityRouter._model_group_can_serve asks the same lookup the route asks, flagged as a health probe
#[async_trait]
impl GroupEligibility for RoutingAdapter {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        let group = probe.model_group;
        healthy_deployments(self, probe)
            .await
            .map_err(|error| verdict(group, &error))
    }
}

// async_get_healthy_deployments(model, request_kwargs, messages, input, health_check_probe=True) on the probe's copy
async fn healthy_deployments(
    adapter: &RoutingAdapter,
    mut probe: EligibilityProbe<'_>,
) -> Result<bool, RouterError> {
    let router = adapter.source.current()?;
    // the window check reads input, which a Responses call carries instead of messages
    if let Some(input) = probe.input {
        probe
            .request_kwargs
            .insert(String::from("input"), input.clone());
    }
    let messages = probe
        .messages
        .map_or(Json::Null, |rows| Json::List(messages_json(rows)));
    let group = probe.model_group;
    let selection = Selection(group, &messages, None, &*probe.request_kwargs, None, None);
    let snapshot = router.catalog_snapshot();
    let facts = adapter.route_facts(&snapshot, &selection).await;
    let skipped = routing_helpers::skipped_ids(selection.3);
    let scoped = routing_helpers::scoped_weights(&router, &selection);
    let request = RouteRequest {
        model: group,
        facts: &facts,
        authority: Authority::default(),
        environment: None,
        specific_deployment: false,
        affinity: None,
        excluded_deployment_ids: &[],
        retry_skipped_deployment_ids: &skipped,
        scoped_weights: scoped.as_ref(),
    };
    let (_, resolved) = adapter.prepare_route(&router, &snapshot, &request)?;
    probe_pool(adapter, &request, &snapshot, resolved).await
}

// the route's own context, flagged so the health filter keeps no all-unhealthy pool as a last resort
async fn probe_pool(
    adapter: &RoutingAdapter,
    request: &RouteRequest<'_>,
    snapshot: &DeploymentCatalog,
    resolved: Resolved,
) -> Result<bool, RouterError> {
    let mut policy = adapter.policy();
    policy.kind = RouteKind::HealthProbe;
    let limits: &(dyn TokenLimits + Sync) = adapter.config.limits.as_ref();
    let params: &(dyn ParamSupport + Sync) = adapter.config.params.as_ref();
    let context = RouteContext {
        request,
        services: adapter.config.services.as_ref(),
        limits,
        params,
        policy,
        clients: None,
        catalog: Some(snapshot),
    };
    let deployments = healthy::pool(&context, resolved)
        .await
        .map_err(|error| selection_error(error, Some(request.model)))?;
    Ok(!deployments.is_empty())
}

// the class the route raised: BadRequestError and its context-window subclass say no, a bare message is LiteLLM's ValueError
fn verdict(group: &str, error: &RouterError) -> EligibilityError {
    let model_group = group.to_owned();
    let message = error.to_string();
    match &error.class {
        ErrorClass::BadRequest(_) => EligibilityError::BadRequest { model_group },
        ErrorClass::ContextWindowExceeded(_) => {
            EligibilityError::ContextWindowExceeded { model_group }
        }
        ErrorClass::Unclassified(_) => EligibilityError::ValueError {
            model_group,
            message,
        },
        ErrorClass::Authentication(_)
        | ErrorClass::NotFound(_)
        | ErrorClass::PermissionDenied(_)
        | ErrorClass::UnprocessableEntity(_)
        | ErrorClass::Timeout(_)
        | ErrorClass::RateLimit(_)
        | ErrorClass::BudgetExceeded(_)
        | ErrorClass::ContentPolicyViolation(_)
        | ErrorClass::ServiceUnavailable(_)
        | ErrorClass::BadGateway(_)
        | ErrorClass::InternalServer(_)
        | ErrorClass::Api(_)
        | ErrorClass::ApiConnection(_)
        | ErrorClass::ApiResponseValidation(_)
        | ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::UnsupportedParams(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::MidStreamFallback(_) => EligibilityError::Unknown {
            model_group,
            message,
        },
    }
}

use super::route_inputs::{RouteShape, prepared_route, route_context};
use super::{RoutingAdapter, RoutingView};
use crate::completion_ports::error_classes::{context, selection_error};
use crate::completion_ports::strategy_switch::settle;
use crate::proxy_router::router::ProxyRouter;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ApiDetails;
use betterlite_models::decisions::Json;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::generalization_integration::model_generalizations::ModelGeneralizations;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::prompt_affinity::json::messages_json;
use betterlite_router::router_core::pipeline::healthy;
use betterlite_router::router_core::route::RouteKind;
use betterlite_router::router_core::services::{
    CoolingDeploymentsFuture, HealthInputsFuture, RouteServices,
};
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::static_eligibility::rpm::RpmUsage;
use betterlite_router::usage_routing::window::UsageWindows;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_completion::types::{RouterError, Selection};
use std::collections::BTreeMap;
use std::sync::Arc;
pub(crate) struct SyncRouteServices(pub(crate) Arc<dyn RouteServices>);
impl RouteServices for SyncRouteServices {
    fn min_cooldown(&self, model_ids: &[String]) -> f64 {
        self.0.min_cooldown(model_ids)
    }
    fn cooldown_list(&self) -> Vec<String> {
        self.0.cooldown_list()
    }
    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        self.0.cooling_deployments(model_ids)
    }
    fn health_inputs(&self) -> HealthInputsFuture<'_> {
        self.0.health_inputs()
    }
    fn model_generalizations(&self) -> Option<&ModelGeneralizations> {
        self.0.model_generalizations()
    }
    fn routing_group(&self, model: &str) -> Option<&RoutingGroup> {
        self.0.routing_group(model)
    }
    fn rpm_counts(&self, model_id: &str, group: &str) -> RpmUsage {
        self.0.rpm_counts(model_id, group)
    }
    fn least_busy(&self) -> Option<Arc<LeastBusy>> {
        self.0.least_busy()
    }
    fn latency(&self) -> Option<&LatencyObservations> {
        self.0.latency()
    }
    fn usage(&self) -> Option<&(dyn UsageWindows + Send + Sync)> {
        self.0.usage()
    }
    fn usage_v2(&self) -> Option<&UsageV2Accounting<RoutingStateStore>> {
        self.0.usage_v2()
    }
    fn cost(&self) -> Option<&CostRouter<WindowCounters<RoutingStateStore>>> {
        self.0.cost()
    }
}
pub fn deployments_for_request(
    router: &ProxyRouter,
    model: &str,
    caller: &UserAPIKeyAuth,
) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let resolver = CatalogResolver {
        catalog: &snapshot,
        model_group_alias: &indexes.alias_targets(),
        model_alias_map: &BTreeMap::new(),
        view: &RoutingView {
            router,
            snapshot: &snapshot,
            indexes: &indexes,
            tag_group: None,
        },
    };
    resolver.deployments_for_request(&LookupRequest {
        model,
        specific_deployment: false,
        authority: Authority {
            team_id: team_id(caller),
            proxy_admin: auth_is_proxy_admin(caller),
        },
    })
}

#[async_trait]
pub trait DeploymentHealth: GroupEligibility {
    async fn healthy_for(
        &self,
        router: &ProxyRouter,
        caller: &UserAPIKeyAuth,
        probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError>;
}

#[async_trait]
impl DeploymentHealth for RoutingAdapter {
    async fn healthy_for(
        &self,
        router: &ProxyRouter,
        caller: &UserAPIKeyAuth,
        probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError> {
        healthy_deployments(self, router, Some(caller), probe).await
    }
}

// ComplexityRouter._model_group_can_serve asks the same lookup the route asks, flagged as a health probe
#[async_trait]
impl GroupEligibility for RoutingAdapter {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        let group = probe.model_group;
        let router = self
            .source
            .current()
            .map_err(|error| verdict(group, &RouterError::from(error)))?;
        healthy_deployments(self, &router, None, probe)
            .await
            .map(|pool| !pool.is_empty())
            .map_err(|error| verdict(group, &error))
    }
}
// async_get_healthy_deployments(model, request_kwargs, messages, input, health_check_probe) on the probe's copy
async fn healthy_deployments(
    adapter: &RoutingAdapter,
    router: &ProxyRouter,
    caller: Option<&UserAPIKeyAuth>,
    probe: EligibilityProbe<'_>,
) -> Result<Vec<DeploymentSpec>, RouterError> {
    let EligibilityProbe {
        model_group,
        messages: rows,
        input: carried,
        request_kwargs,
        health_check_probe,
    } = probe;
    // the window check reads input, which a Responses call carries instead of messages
    if let Some(input) = carried {
        request_kwargs.insert(String::from("input"), input.clone());
    }
    let messages = rows.map_or(Json::Null, |listed| Json::List(messages_json(listed)));
    let selection = Selection(model_group, &messages, None, &*request_kwargs, caller, None);
    // with the flag the health filter keeps no all-unhealthy pool as a last resort
    let kind = if health_check_probe {
        RouteKind::HealthProbe
    } else {
        RouteKind::Selection
    };
    let settled = settle(&adapter.config, router)?;
    let shape = RouteShape {
        specific_deployment: false,
        affinity: None,
        kind,
        synchronous: false,
        settled: &settled,
    };
    let (route, _, resolved) = prepared_route(adapter, router, &selection, shape).await?;
    let request = route.request();
    let context = route_context(adapter, &request, &route);
    healthy::pool(&context, resolved)
        .await
        .map_err(|error| selection_error(error, Some(model_group)))
}
// the class the route raised: BadRequestError and its context-window subclass say no, a bare message is LiteLLM's ValueError
#[must_use]
pub fn verdict(group: &str, error: &RouterError) -> EligibilityError {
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
pub(crate) fn passthrough_router(error: &PassthroughCallError) -> RouterError {
    let message = error.to_string();
    match error {
        PassthroughCallError::UpstreamStatus { headers, .. } => {
            with_headers(RouterError::from(message), headers)
        }
        PassthroughCallError::Mapped(provider) => match &provider.headers {
            Some(headers) => with_headers(api_router(provider.status_code, message), headers),
            None => api_router(provider.status_code, message),
        },
        PassthroughCallError::Routing { status, .. } => api_router(*status, message),
        PassthroughCallError::ProviderNotFound(_)
        | PassthroughCallError::Resolution(_)
        | PassthroughCallError::MantleEndpoint(_)
        | PassthroughCallError::Transport(_) => RouterError::from(message),
    }
}
fn api_router(status: u16, message: String) -> RouterError {
    RouterError::from(ErrorClass::Api(Box::new(ApiDetails {
        context: context(message, None, None),
        status,
    })))
}
fn with_headers(mut router: RouterError, headers: &[(String, String)]) -> RouterError {
    if !headers.is_empty() {
        let held: ResponseHeaders = headers.iter().cloned().collect();
        router.response_headers = Some(Box::new(held));
    }
    router
}

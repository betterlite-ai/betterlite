use super::RoutingAdapter;
use super::route_inputs::{RouteShape, mock_fallback_seed, prepared_route, route_context};
use crate::completion_ports::error_classes::{context, selection_error};
use crate::proxy_router::router::ProxyRouter;
use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::fallback_plans::attempts::attempt_key;
use betterlite_router::generalization_integration::model_generalizations::ModelGeneralizations;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::prompt_affinity::json::messages_json;
use betterlite_router::router_core::pipeline::healthy;
use betterlite_router::router_core::route::RouteKind;
use betterlite_router::router_core::services::{
    CoolingDeploymentsFuture, HealthInputsFuture, RouteServices,
};
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::static_eligibility::rpm::RpmUsage;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError, Selection};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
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
}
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
// async_get_healthy_deployments(model, request_kwargs, messages, input, health_check_probe) on the probe's copy
async fn healthy_deployments(
    adapter: &RoutingAdapter,
    probe: EligibilityProbe<'_>,
) -> Result<bool, RouterError> {
    let EligibilityProbe {
        model_group,
        messages: rows,
        input: carried,
        request_kwargs,
        health_check_probe,
    } = probe;
    let router = adapter.source.current()?;
    // the window check reads input, which a Responses call carries instead of messages
    if let Some(input) = carried {
        request_kwargs.insert(String::from("input"), input.clone());
    }
    let messages = rows.map_or(Json::Null, |listed| Json::List(messages_json(listed)));
    let selection = Selection(model_group, &messages, None, &*request_kwargs, None, None);
    // with the flag the health filter keeps no all-unhealthy pool as a last resort
    let kind = if health_check_probe {
        RouteKind::HealthProbe
    } else {
        RouteKind::Selection
    };
    let shape = RouteShape {
        specific_deployment: false,
        affinity: None,
        kind,
        synchronous: false,
    };
    let (route, _, resolved) = prepared_route(adapter, &router, &selection, shape).await?;
    let request = route.request();
    let context = route_context(adapter, &request, &route);
    let deployments = healthy::pool(&context, resolved)
        .await
        .map_err(|error| selection_error(error, Some(model_group)))?;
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
pub(crate) type HealthLog = Arc<Mutex<Vec<usize>>>;
pub(crate) struct CoolingRecorder {
    pub(crate) inner: Arc<dyn RouteServices>,
    pub(crate) healthy: HealthLog,
}
impl RouteServices for CoolingRecorder {
    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        let cooling = self.inner.cooling_deployments(model_ids);
        let log = Arc::clone(&self.healthy);
        Box::pin(async move {
            let cooled = cooling.await;
            let healthy = model_ids.iter().filter(|id| !cooled.contains(*id)).count();
            let mut held = log.lock().unwrap_or_else(PoisonError::into_inner);
            held.push(healthy);
            cooled
        })
    }
}
pub(crate) type Mocks = BTreeMap<String, ErrorClass>;
const MOCK_SWITCHES: &str =
    "mock_testing_fallbacks mock_testing_context_fallbacks mock_testing_content_policy_fallbacks";
pub(crate) fn mock_targets(run: &FallbackRun) -> Mocks {
    let mut found = Mocks::new();
    for chain in [
        &run.fallbacks,
        &run.context_window_fallbacks,
        &run.content_policy_fallbacks,
    ] {
        if let Ok(encoded) = serde_json::to_string(chain)
            && let Ok(entries) = serde_json::from_str::<Vec<FallbackChainEntry>>(&encoded)
        {
            for entry in entries {
                collect_entry(entry, run, &mut found);
            }
        }
    }
    found
}
fn collect_entry(entry: FallbackChainEntry, run: &FallbackRun, found: &mut Mocks) {
    match entry {
        FallbackChainEntry::Group(groups) => {
            for targets in groups.values() {
                collect_mock_targets(targets, run, found);
            }
        }
        FallbackChainEntry::Target(target) => collect_mock_targets(&[target], run, found),
    }
}
fn collect_mock_targets(targets: &[FallbackTarget], run: &FallbackRun, found: &mut Mocks) {
    for target in targets {
        let FallbackTarget::Parameters(parameters) = target else {
            continue;
        };
        let matched = MOCK_SWITCHES
            .split_ascii_whitespace()
            .find(|key| switch_on(parameters.parameters.get(*key)));
        let Some(switch) = matched else {
            continue;
        };
        let probe = RequestMap::from([
            (String::from("model"), Json::Text(parameters.model.clone())),
            (switch.to_owned(), Json::Bool(true)),
        ]);
        if let Some(class) = mock_fallback_seed(&probe, run) {
            found.insert(attempt_key(target), class);
        }
    }
}
fn switch_on(value: Option<&JsonValue>) -> bool {
    matches!(value, Some(JsonValue::Bool(true)))
        || matches!(value, Some(JsonValue::String(text)) if text.trim().eq_ignore_ascii_case("true"))
}
pub(crate) fn stamp_of(request: &RequestMap) -> Option<BTreeSet<String>> {
    let Some(Json::List(values)) = request.get(ATTEMPTED_TARGETS) else {
        return None;
    };
    let keys = values.iter().filter_map(|value| match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    });
    Some(keys.collect())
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
pub(crate) type Counts = (Option<u32>, Option<u32>);
const fn assign_response<const LEVEL: u16>(target: &mut ResponseDetails<LEVEL>, counts: Counts) {
    target.max_retries = counts.0;
    target.num_retries = counts.1;
}
const fn assign_context(context: &mut ErrorContext, counts: Counts) {
    context.max_retries = counts.0;
    context.num_retries = counts.1;
}
pub(crate) fn set_retry_counts(class: &mut ErrorClass, counts: Counts) {
    match class {
        ErrorClass::Authentication(details) => assign_response(details, counts),
        ErrorClass::NotFound(details) => assign_response(details, counts),
        ErrorClass::PermissionDenied(details) => assign_response(details, counts),
        ErrorClass::BadRequest(details)
        | ErrorClass::ContextWindowExceeded(details)
        | ErrorClass::ContentPolicyViolation(details) => assign_response(details, counts),
        ErrorClass::UnprocessableEntity(details) => assign_response(details, counts),
        ErrorClass::Timeout(details) => assign_context(&mut details.context, counts),
        ErrorClass::RateLimit(details) => assign_context(&mut details.context, counts),
        ErrorClass::Api(details) => assign_context(&mut details.context, counts),
        ErrorClass::ServiceUnavailable(context)
        | ErrorClass::BadGateway(context)
        | ErrorClass::InternalServer(context)
        | ErrorClass::ApiConnection(context)
        | ErrorClass::ApiResponseValidation(context)
        | ErrorClass::UnsupportedParams(context) => assign_context(context, counts),
        ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::BudgetExceeded(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::MidStreamFallback(_)
        | ErrorClass::Unclassified(_) => {}
    }
}

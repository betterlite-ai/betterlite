use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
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
use betterlite_sdk::router_completion::types::{RouterError, Selection};

use super::RoutingAdapter;
use super::route_inputs::{RouteShape, prepared_route, route_context};
use crate::completion_ports::error_classes::selection_error;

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

#[cfg(test)]
mod tests {
    use super::{
        CoolingDeploymentsFuture, HealthInputsFuture, LeastBusy, ModelGeneralizations,
        RouteServices, RoutingGroup, RpmUsage, SyncRouteServices,
    };
    use crate::completion_ports::tests::support::{Services, entry, parts, text, two_deployments};
    use crate::completion_ports::tests::{Candidates, routed, weighted_request, weights_json};
    use crate::proxy_router::router::ProxyRouter;
    use async_trait::async_trait;
    use betterlite_config::sections::local_ttl_cache;
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_router::cooldown_state::filter::HealthInputs;
    use betterlite_router::routing_plugins::error::PluginCallError;
    use betterlite_router::routing_plugins::{RoutingContext, RoutingPlugin};
    use betterlite_router::routing_value_store::{Clock, local_store};
    use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
    use betterlite_sdk::router_completion::ports::Routing as _;
    use betterlite_sdk::router_completion::types::Selection;
    use std::collections::BTreeSet;
    use std::future::ready;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingPlugin(AtomicUsize);
    #[async_trait]
    impl RoutingPlugin for CountingPlugin {
        async fn run(&self, _context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }
    }
    #[tokio::test]
    async fn request_kwargs_filter_pool() {
        let mut request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
        let metadata = JsonObject::from([(
            String::from("_routing_plugin_candidate_models"),
            Json::List(vec![text("openai/gpt-4o-mini")]),
        )]);
        request.insert(String::from("metadata"), Json::Object(metadata));
        let routing = routed(two_deployments(), Candidates);
        let messages = request.get("messages").cloned().unwrap();
        let selection = Selection("chat", &messages, None, &request, None, None);
        let picked = routing.select(&selection).await.unwrap();
        assert_eq!(picked.model_info.get("id"), Some(&text("dep-b")));
    }
    #[tokio::test]
    async fn configured_plugins_refuse_synchronous_selection() {
        let mut router = ProxyRouter::build(parts(vec![
            entry("chat", "dep-a", "openai/gpt-4o"),
            entry("chat", "dep-b", "openai/gpt-4o-mini"),
        ]))
        .unwrap();
        let plugin = Arc::new(CountingPlugin(AtomicUsize::new(0)));
        let installed: Arc<dyn RoutingPlugin> = Arc::clone(&plugin);
        router.routing_plugins.push(installed);
        let mut routing = routed(Arc::new(router), Services);
        let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
        let messages = request.get("messages").cloned().unwrap();
        let selection = Selection("chat", &messages, None, &request, None, None);
        let error = routing.select_sync(&selection).await.unwrap_err();
        assert!(error.to_string().contains("routing-plugin pipeline"));
        Arc::get_mut(&mut routing.config).unwrap().strategy = RoutingStrategy::UsageBasedRouting;
        let legacy = routing.select(&selection).await.unwrap_err();
        assert!(legacy.to_string().contains("routing-plugin pipeline"));
        assert_eq!(plugin.0.load(Ordering::Relaxed), 0_usize);
    }
    struct WiredSync {
        generalizations: ModelGeneralizations,
        group: RoutingGroup,
        busy: Arc<LeastBusy>,
    }
    impl RouteServices for WiredSync {
        fn min_cooldown(&self, _model_ids: &[String]) -> f64 {
            9.5_f64
        }
        fn cooldown_list(&self) -> Vec<String> {
            vec![String::from("dep-a")]
        }
        fn cooling_deployments<'read>(
            &'read self,
            _model_ids: &'read [String],
        ) -> CoolingDeploymentsFuture<'read> {
            Box::pin(ready(vec![String::from("cooled")]))
        }
        fn health_inputs(&self) -> HealthInputsFuture<'_> {
            Box::pin(ready(HealthInputs {
                enabled: true,
                has_allowed_fails_policy: false,
                scoped_groups: None,
                unhealthy: BTreeSet::new(),
            }))
        }
        fn model_generalizations(&self) -> Option<&ModelGeneralizations> {
            Some(&self.generalizations)
        }
        fn routing_group(&self, _model: &str) -> Option<&RoutingGroup> {
            Some(&self.group)
        }
        fn rpm_counts(&self, _model_id: &str, _group: &str) -> RpmUsage {
            RpmUsage::Skipped
        }
        fn least_busy(&self) -> Option<Arc<LeastBusy>> {
            Some(Arc::clone(&self.busy))
        }
    }
    #[tokio::test]
    async fn synchronous_services_delegate_blocking_reads() {
        let clock: Clock = Arc::new(|| 0.0_f64);
        let local = local_store(&local_ttl_cache::Settings::default(), clock).unwrap();
        let supplied = Arc::new(WiredSync {
            generalizations: ModelGeneralizations::default(),
            group: RoutingGroup::new(String::from("g"), Vec::new(), "lar1", None, None).unwrap(),
            busy: Arc::new(LeastBusy {
                local,
                shared: None,
            }),
        });
        let wired: Arc<dyn RouteServices> = Arc::clone(&supplied);
        let sync = SyncRouteServices(wired);
        assert_eq!(sync.min_cooldown(&[]), supplied.min_cooldown(&[]));
        assert_eq!(sync.cooldown_list(), supplied.cooldown_list());
        let ids: Vec<String> = Vec::new();
        let cooling = supplied.cooling_deployments(&ids).await;
        assert_eq!(sync.cooling_deployments(&ids).await, cooling);
        let health = supplied.health_inputs().await;
        assert_eq!(sync.health_inputs().await, health);
        let rpm = supplied.rpm_counts("dep-a", "g");
        assert_eq!(sync.rpm_counts("dep-a", "g"), rpm);
        assert_eq!(rpm, RpmUsage::Skipped);
        let general = sync.model_generalizations().unwrap();
        assert!(ptr::eq(general, supplied.model_generalizations().unwrap()));
        let group = sync.routing_group("g").unwrap();
        assert!(ptr::eq(group, supplied.routing_group("g").unwrap()));
        assert_eq!(group.group_name.as_str(), "g");
        let busy = sync.least_busy().unwrap();
        assert!(Arc::ptr_eq(&busy, &supplied.least_busy().unwrap()));
    }
}

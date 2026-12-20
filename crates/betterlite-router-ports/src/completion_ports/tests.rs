#![cfg(test)]

pub(crate) mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::retry_policy::backoff::BackoffSettings;
use betterlite_router::retry_policy::policy::RetryPolicies;
use betterlite_router::router_core::pipeline::{self, StrategyRoute};
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RoutePolicy, RouteRequest,
};
use betterlite_router::routing_timeouts::plan::RouterTimeouts;
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::StrategyOverride;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{
    Compaction as _, ErrorStamps as _, FallbackRuns as _, Routing as _,
};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, FallbackRun, RouterError, Selection,
};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;

use self::support::{
    Absent, COOLDOWN, Cooldowns, OverLimit, Services, Unknown, Unlimited, chat_request, lock,
    routing_config, server_error, text, two_deployments,
};
use super::compaction::CompactionAdapter;
use super::errors::{RETRY_SKIPPED, sdk_deployment};
use super::fallbacks::{FallbacksAdapter, FallbacksConfig};
use super::routing::RoutingAdapter;
use super::routing_helpers::{RoutingView, facts_for, resolved_aliases};
use super::stamps::StampsAdapter;
use crate::proxy_router::router::ProxyRouter;

const NO_ROUTER: &str = "No models configured on proxy";

fn first_deployment(router: &ProxyRouter) -> Deployment {
    sdk_deployment(router.catalog_snapshot().models.first().unwrap())
}

fn adapter(router: Arc<ProxyRouter>) -> RoutingAdapter {
    RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
    }
}

// B016's pipeline run straight over the catalog: the pick each selection adapter has to agree with.
async fn router_pick(router: &ProxyRouter, request: &RequestMap, skipped: &[String]) -> String {
    let messages = request.get("messages").cloned().unwrap();
    let facts = facts_for(&Selection("chat", &messages, None, request, None), request);
    let route_request = RouteRequest {
        model: "chat",
        facts: &facts,
        authority: Authority::default(),
        environment: None,
        specific_deployment: false,
        affinity_pinned: false,
        excluded_deployment_ids: &[],
        retry_skipped_deployment_ids: skipped,
    };
    let context = RouteContext {
        request: &route_request,
        services: &Services,
        limits: &Unlimited,
        params: &Unknown,
        policy: RoutePolicy {
            enable_pre_call_checks: true,
            drop_params: false,
            prompt: PromptInputs::default(),
        },
        clients: None,
    };
    let snapshot = router.catalog_snapshot();
    let aliases = resolved_aliases(&router.aliases);
    let model_alias = BTreeMap::new();
    let view = RoutingView { router };
    let resolver = CatalogResolver {
        catalog: &snapshot,
        model_group_alias: &aliases,
        model_alias_map: &model_alias,
        view: &view,
    };
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    let groups = RoutingGroups::default();
    let shadowing = BTreeSet::new();
    let mut route = StrategyRoute {
        dispatch: &mut dispatch,
        override_strategy: StrategyOverride::Absent,
        scope: RoutingScope {
            groups: &groups,
            shadowing: &shadowing,
        },
    };
    let resolved = pipeline::prepare(&resolver, &context, &mut route).unwrap();
    let mut random = StdRng::seed_from_u64(7);
    let attempt = pipeline::route(&context, &mut dispatch, resolved, &mut random)
        .await
        .unwrap();
    attempt.deployment.id().unwrap().to_owned()
}

#[rstest]
#[case::first_skipped("dep-a", "dep-b")]
#[case::second_skipped("dep-b", "dep-a")]
#[tokio::test]
async fn selection_matches_the_router(
    #[case] skipped: &str,
    #[case] expected: &str,
    #[values(false, true)] blocking: bool,
) {
    let router = two_deployments();
    let mut request = chat_request("chat");
    request.insert(RETRY_SKIPPED.to_owned(), Json::List(vec![text(skipped)]));
    let own = router_pick(&router, &request, &[skipped.to_owned()]).await;
    assert_eq!(own, expected);
    let routing = adapter(router);
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None);
    let picked = if blocking {
        routing.select_sync(&selection).await
    } else {
        routing.select(&selection).await
    };
    assert_eq!(picked.unwrap().model_info.get("id"), Some(&text(&own)));
    assert!(routing.model_names_contains("chat"));
    assert!(!routing.model_names_contains("dep-a"));
    assert!(routing.has_model_id(expected));
    assert!(!routing.has_model_id("chat"));
}

#[tokio::test]
async fn selection_without_router() {
    let routing = RoutingAdapter {
        source: Arc::new(Absent),
        config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
    };
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None);
    let error = routing.select(&selection).await.unwrap_err();
    assert_eq!(error.to_string(), NO_ROUTER);
    let blocking = routing.select_sync(&selection).await.unwrap_err();
    assert_eq!(blocking.to_string(), NO_ROUTER);
    assert!(!routing.model_names_contains("chat"));
    assert!(!routing.has_model_id("dep-a"));
    assert!(!routing.blocks("chat", &text("answer"), &request));
}

fn stamped_deployment(retries: Option<Json>) -> Deployment {
    let mut params = JsonObject::from([(String::from("model"), text("openai/gpt-4o"))]);
    if let Some(value) = retries {
        params.insert(String::from("num_retries"), value);
    }
    Deployment {
        model_name: String::from("chat"),
        litellm_params: params,
        model_info: JsonObject::from([(String::from("id"), text("dep-a"))]),
    }
}

#[rstest]
#[case::number(
    Some(Json::Number(Number::from(3_u8))),
    None,
    None,
    Some(3),
    Some("dep-a")
)]
#[case::text(Some(text(" 2 ")), None, None, Some(2), Some("dep-a"))]
#[case::unreadable(Some(text("two")), None, None, None, Some("dep-a"))]
#[case::absent(None, None, None, None, Some("dep-a"))]
#[case::kwargs_model_info(None, Some("dep-kwargs"), None, None, Some("dep-kwargs"))]
#[case::already_stamped(Some(text("2")), None, Some(9), Some(9), Some("dep-first"))]
fn stamps_retries_and_failed_id(
    #[case] retries: Option<Json>,
    #[case] kwargs_id: Option<&str>,
    #[case] earlier: Option<i64>,
    #[case] expected_retries: Option<i64>,
    #[case] expected_id: Option<&str>,
) {
    let stamps = StampsAdapter {
        source: Arc::new(two_deployments()),
    };
    let mut request = chat_request("chat");
    if let Some(id) = kwargs_id {
        let info = JsonObject::from([(String::from("id"), text(id))]);
        request.insert(String::from("model_info"), Json::Object(info));
    }
    let mut error = RouterError::from(server_error());
    if let Some(count) = earlier {
        error.num_retries = Some(count);
        error.failed_deployment_id = Some(String::from("dep-first"));
    }
    stamps.stamp(&mut error, &stamped_deployment(retries), &request);
    assert_eq!(error.num_retries, expected_retries);
    assert_eq!(error.failed_deployment_id.as_deref(), expected_id);
}

#[test]
fn stamps_without_router() {
    let stamps = StampsAdapter {
        source: Arc::new(Absent),
    };
    let mut error = RouterError::from(server_error());
    let deployment = stamped_deployment(Some(text("2")));
    stamps.stamp(&mut error, &deployment, &chat_request("chat"));
    assert_eq!(error.num_retries, None);
    assert_eq!(error.failed_deployment_id, None);
}

// The router attempt in small: pick through the routing adapter, then fail the first pick the way B017 stamps it.
struct FirstPickFails {
    routing: RoutingAdapter,
    picks: Mutex<Vec<String>>,
}

#[async_trait]
impl AsyncAttempt for FirstPickFails {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let messages = request.get("messages").cloned().unwrap();
        let selection = Selection("chat", &messages, None, &request, None);
        let picked = self.routing.select(&selection).await?;
        let Some(Json::Text(id)) = picked.model_info.get("id") else {
            panic!("every catalog deployment has an id");
        };
        let first = {
            let mut picks = lock(&self.picks);
            picks.push(id.clone());
            picks.len() == 1
        };
        if first {
            let mut error = RouterError::from(server_error());
            error.failed_deployment_id = Some(id.clone());
            return Err(error);
        }
        Ok(AsyncAnswer::Response(Box::new(text(id))))
    }
}

#[tokio::test]
async fn fallback_takes_second_pick() {
    let router = two_deployments();
    let fallbacks = FallbacksAdapter {
        source: Arc::new(Arc::clone(&router)),
        config: Arc::new(FallbacksConfig {
            policies: RetryPolicies::default(),
            num_retries: 1,
            backoff: BackoffSettings {
                initial_retry_delay: 0.0_f64,
                max_retry_delay: 0.0_f64,
                jitter: 0.0_f64,
                min_timeout: 0.0_f64,
            },
            timeouts: RouterTimeouts {
                timeout: COOLDOWN,
                stream_timeout: None,
                request_timeout: None,
                default_stream_timeout: None,
            },
            max_fallbacks: 5,
            access: None,
            budget: None,
        }),
    };
    let attempt = Arc::new(FirstPickFails {
        routing: adapter(router),
        picks: Mutex::new(Vec::new()),
    });
    let run = FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
    };
    let handed: Arc<dyn AsyncAttempt> = Arc::<FirstPickFails>::clone(&attempt);
    let answer = fallbacks.run(Box::new(run), handed).await.unwrap();
    let picks = lock(&attempt.picks).clone();
    assert_eq!(picks.len(), 2);
    assert_ne!(picks.first(), picks.last());
    let AsyncAnswer::Response(body) = answer else {
        panic!("the second deployment answers with a response");
    };
    assert_eq!(*body, text(picks.last().unwrap()));
}

#[tokio::test]
async fn pre_call_limit_cools_once() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let cooldowns = Arc::new(Cooldowns::default());
    let cooldown: Arc<dyn SetCooldown> = Arc::<Cooldowns>::clone(&cooldowns);
    let check: Arc<dyn DeploymentPreCallCheck> = Arc::new(OverLimit);
    let routing = RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(routing_config(vec![check], cooldown)),
    };
    let request = chat_request("chat");
    let refused = "deployment dep-a is over its limit";
    let error = routing.check(&deployment, &request).await.unwrap_err();
    assert_eq!(error.to_string(), refused);
    let blocking = routing.check_sync(&deployment, &request).await.unwrap_err();
    assert_eq!(blocking.to_string(), refused);
    let expected = vec![(String::from("dep-a"), Some(COOLDOWN))];
    assert_eq!(*lock(&cooldowns.0), expected);
    let passing = adapter(two_deployments());
    passing.check(&deployment, &request).await.unwrap();
}

#[tokio::test]
async fn compaction_keeps_request() {
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let mut request = chat_request("chat");
    request.insert(String::from("max_tokens"), Json::Number(Number::from(5_u8)));
    let compaction = CompactionAdapter {
        source: Arc::new(router),
    };
    let compacted = compaction
        .compact(&deployment, request.clone(), "chat")
        .await
        .unwrap();
    assert_eq!(compacted, request);
    let absent = CompactionAdapter {
        source: Arc::new(Absent),
    };
    let error = absent
        .compact(&deployment, request, "chat")
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), NO_ROUTER);
}

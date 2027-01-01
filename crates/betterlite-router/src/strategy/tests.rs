#![cfg(test)]

use std::iter;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use chrono::Utc;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::cost_routing::service::{CostRouter, SuccessEvent as CostSuccess};
use crate::cost_routing::window::WindowCounters;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::latency_observations::LatencyObservations;
use crate::latency_observations::event::{
    Channel, RequestChannels, SuccessEvent as LatencySuccess,
};
use crate::latency_observations::settings::Settings as LatencySettings;
use crate::least_busy::LeastBusy;
use crate::least_busy::identity::request_count_key;
use crate::router_core::candidates::weights;
use crate::router_core::services::RouteServices;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, deployment, in_flight_store, route_context, route_request,
    strategy_context,
};
use crate::routing_state::Settings as CounterSettings;
use crate::routing_state::counter::RouterCounters;
use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::RoutingValueStore;
use crate::simple_shuffle::{pick, scoped};
use crate::static_eligibility::request::RequestFacts;
use crate::strategy::{Strategy, select};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::{Resolution, ResolutionSource};
use crate::usage_routing::window::{Counts, UsageWindows, WindowError};
use crate::usage_v2_accounting::UsageV2Accounting;
use crate::usage_v2_accounting::success::{
    HiddenParams, StandardLoggingObject, SuccessEvent as UsageSuccess,
};

const SEED: u64 = 11;
const PICKS: usize = 4000;

// A deployment of the chat group whose own weight is the given value
fn weighted(id: &str, weight: u64) -> DeploymentSpec {
    deployment(
        "chat",
        id,
        &[("weight", Json::Number(Number::from(weight)))],
    )
}

fn group(entries: &[(&str, f64)]) -> Group {
    entries
        .iter()
        .map(|(id, weight)| ((*id).to_owned(), *weight))
        .collect()
}

// The picks one arm makes over the pool for a request to the chat group, through the given services
async fn arm_picks(
    strategy: RoutingStrategy,
    deployments: &[DeploymentSpec],
    scoped_weights: Option<&Group>,
    services: &dyn RouteServices,
) -> Vec<usize> {
    let facts = RequestFacts::default();
    let mut request = route_request("chat", &facts);
    request.scoped_weights = scoped_weights;
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, services, &limits, &params);
    let mut dispatch = StrategyDispatch::new(strategy, None).unwrap();
    let resolution = Resolution {
        strategy,
        selector: None,
        source: ResolutionSource::Default,
        bound: false,
        ignored_override: None,
    };
    let arm = Strategy::of(strategy).unwrap();
    let mut random = StdRng::seed_from_u64(SEED);
    let mut chosen = Vec::new();
    for _pick in 0..PICKS {
        let context = strategy_context(deployments, &route, &mut dispatch, &resolution);
        chosen.push(select(arm, context, &mut random).await.unwrap());
    }
    chosen
}

// The picks B023's scoped select gives over the same pool and seed
fn scoped_sequence(deployments: &[DeploymentSpec], weights_group: &Group) -> Vec<usize> {
    let ids = deployments.iter().map(|spec| spec.id().unwrap());
    let eligible: Vec<_> = ids.zip(weights(deployments).unwrap()).collect();
    let mut random = StdRng::seed_from_u64(SEED);
    iter::repeat_with(|| scoped::select(&eligible, weights_group, &mut random).unwrap())
        .take(PICKS)
        .collect()
}

// The picks the deployments' own weight, rpm and tpm give over the same seed
fn metric_sequence(deployments: &[DeploymentSpec]) -> Vec<usize> {
    let candidates = weights(deployments).unwrap();
    let mut random = StdRng::seed_from_u64(SEED);
    iter::repeat_with(|| pick(&candidates, &mut random).unwrap())
        .take(PICKS)
        .collect()
}

fn tally(picks: &[usize], index: usize) -> usize {
    picks.iter().filter(|picked| **picked == index).count()
}

#[tokio::test]
async fn scoped_weights_drive_the_pick_and_repeat_the_select_sequence() {
    let pool = [weighted("a", 9), weighted("b", 0), weighted("c", 9)];
    let weights_group = group(&[("a", 1.0_f64), ("b", 3.0_f64)]);
    let picks = arm_picks(
        RoutingStrategy::SimpleShuffle,
        &pool,
        Some(&weights_group),
        &NoServices,
    )
    .await;
    assert_eq!(picks, scoped_sequence(&pool, &weights_group));
    assert_eq!(tally(&picks, 2), 0);
    assert!((800..=1200).contains(&tally(&picks, 0)), "{picks:?}");
    assert!((2800..=3200).contains(&tally(&picks, 1)), "{picks:?}");
}

#[tokio::test]
async fn scoped_all_zero_weights_fall_back_to_the_deployment_weight() {
    let pool = [weighted("a", 1), weighted("b", 3), weighted("c", 0)];
    let weights_group = group(&[("a", 0.0_f64), ("c", 0.0_f64)]);
    let picks = arm_picks(
        RoutingStrategy::SimpleShuffle,
        &pool,
        Some(&weights_group),
        &NoServices,
    )
    .await;
    assert_eq!(picks, metric_sequence(&pool));
    assert_eq!(tally(&picks, 2), 0);
    assert!(tally(&picks, 0) > 0 && tally(&picks, 1) > tally(&picks, 0));
}

#[tokio::test]
async fn scoped_weights_for_another_group_change_nothing() {
    let pool = [weighted("a", 1), weighted("b", 3), weighted("c", 0)];
    let other_group = group(&[("x", 1.0_f64), ("y", 5.0_f64)]);
    let picks = arm_picks(
        RoutingStrategy::SimpleShuffle,
        &pool,
        Some(&other_group),
        &NoServices,
    )
    .await;
    assert_eq!(picks, metric_sequence(&pool));
    assert_eq!(
        picks,
        arm_picks(RoutingStrategy::SimpleShuffle, &pool, None, &NoServices).await
    );
    assert_eq!(tally(&picks, 2), 0);
}

#[tokio::test]
async fn scoped_weights_name_a_zero_weight_deployment_alone() {
    let pool = [weighted("a", 5), weighted("b", 0)];
    let weights_group = group(&[("a", 0.0_f64), ("b", 0.5_f64)]);
    let picks = arm_picks(
        RoutingStrategy::SimpleShuffle,
        &pool,
        Some(&weights_group),
        &NoServices,
    )
    .await;
    assert_eq!(picks, vec![1; PICKS]);
}

// A router whose services hold the given strategy state and nothing else
struct Stateful {
    least_busy: Option<Arc<LeastBusy>>,
    latency: Option<LatencyObservations>,
    usage: Option<TokenWindows>,
    usage_v2: Option<UsageV2Accounting<RoutingStateStore>>,
    cost: Option<CostRouter<WindowCounters<RoutingStateStore>>>,
}

impl RouteServices for Stateful {
    fn least_busy(&self) -> Option<Arc<LeastBusy>> {
        self.least_busy.clone()
    }

    fn latency(&self) -> Option<&LatencyObservations> {
        self.latency.as_ref()
    }

    fn usage(&self) -> Option<&(dyn UsageWindows + Send + Sync)> {
        let windows: &(dyn UsageWindows + Send + Sync) = self.usage.as_ref()?;
        Some(windows)
    }

    fn usage_v2(&self) -> Option<&UsageV2Accounting<RoutingStateStore>> {
        self.usage_v2.as_ref()
    }

    fn cost(&self) -> Option<&CostRouter<WindowCounters<RoutingStateStore>>> {
        self.cost.as_ref()
    }
}

// A usage window store whose tpm window holds the given counts in every minute, and whose rpm window holds none
struct TokenWindows(Counts);

impl UsageWindows for TokenWindows {
    fn read(&self, key: &str) -> Result<Option<Counts>, WindowError> {
        Ok(key.contains(":tpm:").then(|| self.0.clone()))
    }

    fn write(&self, _key: &str, _counts: &Counts, _ttl_seconds: i64) -> Result<(), WindowError> {
        Ok(())
    }
}

// The router counters over the given local store, with no shared tier to sync to
fn local_counters(values: &Arc<RoutingValueStore>) -> Arc<RouterCounters<RoutingStateStore>> {
    let settings = CounterSettings {
        sync_interval: None,
        default_sync_interval: Duration::from_secs(1),
        should_batch_redis_writes: false,
    };
    Arc::new(RouterCounters::new(settings, Arc::clone(values), None))
}

fn pool() -> [DeploymentSpec; 2] {
    [deployment("chat", "a", &[]), deployment("chat", "b", &[])]
}

// a chat call on the deployment that took the given seconds from start to end
fn chat_success(id: &str, seconds: i64) -> LatencySuccess<'_> {
    LatencySuccess {
        call_type: None,
        channels: RequestChannels {
            litellm_metadata: Channel::Present(Some("chat")),
            metadata: Channel::Absent,
        },
        deployment_id: Some(id),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::from(seconds),
        completion_start_time: None,
        usage: None,
    }
}

#[tokio::test]
async fn stateful_least_busy_picks_the_fewest_in_flight_calls() {
    let service = LeastBusy {
        local: in_flight_store(),
        shared: None,
    };
    let busy = request_count_key("chat", "a").unwrap();
    assert!(service.add_local(&busy, 3_i64).is_none());
    let idle = request_count_key("chat", "b").unwrap();
    assert!(service.add_local(&idle, 1_i64).is_none());
    let services = Stateful {
        least_busy: Some(Arc::new(service)),
        latency: None,
        usage: None,
        usage_v2: None,
        cost: None,
    };
    let deployments = pool();
    let counted = arm_picks(RoutingStrategy::LeastBusy, &deployments, None, &services).await;
    assert_eq!(counted, vec![1; PICKS]);
    let cold = arm_picks(RoutingStrategy::LeastBusy, &deployments, None, &NoServices).await;
    assert_eq!(cold, vec![0; PICKS]);
}

#[tokio::test]
async fn stateful_latency_picks_the_lowest_latency() {
    let service =
        LatencyObservations::new(LatencySettings::default(), Arc::new(|| 1_700_000_000.0_f64))
            .unwrap();
    service.record_success(&chat_success("a", 5_i64)).unwrap();
    service.record_success(&chat_success("b", 1_i64)).unwrap();
    let services = Stateful {
        least_busy: None,
        latency: Some(service),
        usage: None,
        usage_v2: None,
        cost: None,
    };
    let deployments = pool();
    let ranked = arm_picks(
        RoutingStrategy::LatencyBasedRouting,
        &deployments,
        None,
        &services,
    )
    .await;
    assert_eq!(ranked, vec![1; PICKS]);
    // two unseen deployments tie at zero, so the cold pick draws both
    let cold = arm_picks(
        RoutingStrategy::LatencyBasedRouting,
        &deployments,
        None,
        &NoServices,
    )
    .await;
    assert!(tally(&cold, 0) > 0 && tally(&cold, 1) > 0, "{cold:?}");
}

#[tokio::test]
async fn stateful_usage_picks_the_lowest_usage() {
    let counts = Counts::from([("a".to_owned(), 100_i64), ("b".to_owned(), 10_i64)]);
    let services = Stateful {
        least_busy: None,
        latency: None,
        usage: Some(TokenWindows(counts)),
        usage_v2: None,
        cost: None,
    };
    let deployments = pool();
    let used = arm_picks(
        RoutingStrategy::UsageBasedRouting,
        &deployments,
        None,
        &services,
    )
    .await;
    assert_eq!(used, vec![1; PICKS]);
    let cold = arm_picks(
        RoutingStrategy::UsageBasedRouting,
        &deployments,
        None,
        &NoServices,
    )
    .await;
    assert_eq!(cold, vec![0; PICKS]);
}

#[tokio::test]
async fn stateful_usage_v2_picks_the_lowest_usage() {
    let accounting = UsageV2Accounting {
        counters: local_counters(&Arc::new(in_flight_store())),
        ttl: Duration::from_secs(60),
    };
    let success = UsageSuccess {
        call_type: None,
        standard_logging_object: Some(StandardLoggingObject {
            model_group: Some("chat"),
            hidden_params: HiddenParams {
                litellm_model_name: Some("openai/a"),
            },
            model_id: Some("a"),
            total_tokens: 100,
        }),
    };
    assert!(accounting.log_success_now(&success, Utc::now()).is_some());
    let services = Stateful {
        least_busy: None,
        latency: None,
        usage: None,
        usage_v2: Some(accounting),
        cost: None,
    };
    let deployments = pool();
    let used = arm_picks(
        RoutingStrategy::UsageBasedRoutingV2,
        &deployments,
        None,
        &services,
    )
    .await;
    assert_eq!(used, vec![1; PICKS]);
    // two unused deployments tie, so the cold pick draws both
    let cold = arm_picks(
        RoutingStrategy::UsageBasedRoutingV2,
        &deployments,
        None,
        &NoServices,
    )
    .await;
    assert!(tally(&cold, 0) > 0 && tally(&cold, 1) > 0, "{cold:?}");
}

// a cheap deployment that allows 500 tokens a minute, and a dear one with no limit
fn priced_pool() -> [DeploymentSpec; 2] {
    let price = |cost: &str| Json::Number(cost.parse::<Number>().unwrap());
    let cheap = [
        ("input_cost_per_token", price("0.001")),
        ("output_cost_per_token", price("0.001")),
        ("tpm", Json::Number(Number::from(500_u64))),
    ];
    let dear = [
        ("input_cost_per_token", price("0.01")),
        ("output_cost_per_token", price("0.01")),
    ];
    [
        deployment("chat", "a", &cheap),
        deployment("chat", "b", &dear),
    ]
}

#[tokio::test]
async fn stateful_cost_skips_the_cheapest_past_its_window() {
    let values = Arc::new(in_flight_store());
    let windows = WindowCounters {
        counters: local_counters(&values),
        values,
    };
    let router = CostRouter::new(windows, Arc::new(|| SystemTime::UNIX_EPOCH));
    let used = CostSuccess {
        call_type: None,
        model_group: Some("chat"),
        deployment_id: Some("a"),
        total_tokens: 1000,
    };
    router.record_success(&used).await;
    let deployments = priced_pool();
    let services = Stateful {
        least_busy: None,
        latency: None,
        usage: None,
        usage_v2: None,
        cost: Some(router),
    };
    let cost = RoutingStrategy::CostBasedRouting;
    let priced = arm_picks(cost, &deployments, None, &services).await;
    assert_eq!(priced, vec![1; PICKS]);
    let cold = arm_picks(cost, &deployments, None, &NoServices).await;
    assert_eq!(cold, vec![0; PICKS]);
}

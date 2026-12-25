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
use crate::deployment_affinity::tests::support::shared_store;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::latency_observations::LatencyObservations;
use crate::latency_observations::event::{
    Channel, RequestChannels, SuccessEvent as LatencySuccess,
};
use crate::latency_observations::settings::Settings as LatencySettings;
use crate::least_busy::LeastBusy;
use crate::router_core::candidates::weights;
use crate::router_core::services::RouteServices;
use crate::router_core::tests::support::{
    Counted, NoLimits, NoServices, Providers, count_in_flight, deployment, group_and_ids,
    in_flight_store, route_context, route_request, strategy_context,
};
use crate::routing_state::Settings as CounterSettings;
use crate::routing_state::counter::RouterCounters;
use crate::routing_state_store::RoutingStateStore;
use crate::routing_state_store::test_support::FakeRedis;
use crate::routing_value_store::{RouteKey, RoutingValueStore};
use crate::simple_shuffle::{pick, scoped};
use crate::static_eligibility::request::RequestFacts;
use crate::strategy::{Strategy, select};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::{Resolution, ResolutionSource};
use crate::usage_routing::window::{Counts, UsageWindows, WindowError};
use crate::usage_routing_v2::selection::CounterKeys;
use crate::usage_v2_accounting::UsageV2Accounting;

const SEED: u64 = 11;
const PICKS: usize = 4000;
const SEEDS: u64 = 16;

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

// The simple-shuffle arm's picks over the pool, for a request that carries the given scoped weights
async fn shuffled(deployments: &[DeploymentSpec], scoped_weights: Option<&Group>) -> Vec<usize> {
    let facts = RequestFacts::default();
    let mut request = route_request("chat", &facts);
    request.scoped_weights = scoped_weights;
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    let resolution = Resolution {
        strategy: RoutingStrategy::SimpleShuffle,
        selector: None,
        source: ResolutionSource::Default,
        bound: false,
        ignored_override: None,
    };
    let mut random = StdRng::seed_from_u64(SEED);
    let mut picks = Vec::new();
    for _pick in 0..PICKS {
        let context = strategy_context(deployments, &route, &mut dispatch, &resolution);
        let index = select(Strategy::SimpleShuffle, context, &mut random)
            .await
            .unwrap();
        picks.push(index);
    }
    picks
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
    let picks = shuffled(&pool, Some(&weights_group)).await;
    assert_eq!(picks, scoped_sequence(&pool, &weights_group));
    assert_eq!(tally(&picks, 2), 0);
    assert!((800..=1200).contains(&tally(&picks, 0)), "{picks:?}");
    assert!((2800..=3200).contains(&tally(&picks, 1)), "{picks:?}");
}

#[tokio::test]
async fn scoped_all_zero_weights_fall_back_to_the_deployment_weight() {
    let pool = [weighted("a", 1), weighted("b", 3), weighted("c", 0)];
    let weights_group = group(&[("a", 0.0_f64), ("c", 0.0_f64)]);
    let picks = shuffled(&pool, Some(&weights_group)).await;
    assert_eq!(picks, metric_sequence(&pool));
    assert_eq!(tally(&picks, 2), 0);
    assert!(tally(&picks, 0) > 0 && tally(&picks, 1) > tally(&picks, 0));
}

#[tokio::test]
async fn scoped_weights_for_another_group_change_nothing() {
    let pool = [weighted("a", 1), weighted("b", 3), weighted("c", 0)];
    let other_group = group(&[("x", 1.0_f64), ("y", 5.0_f64)]);
    let picks = shuffled(&pool, Some(&other_group)).await;
    assert_eq!(picks, metric_sequence(&pool));
    assert_eq!(picks, shuffled(&pool, None).await);
    assert_eq!(tally(&picks, 2), 0);
}

#[tokio::test]
async fn scoped_weights_name_a_zero_weight_deployment_alone() {
    let pool = [weighted("a", 5), weighted("b", 0)];
    let weights_group = group(&[("a", 0.0_f64), ("b", 0.5_f64)]);
    let picks = shuffled(&pool, Some(&weights_group)).await;
    assert_eq!(picks, vec![1; PICKS]);
}

// a router that holds the latency samples its success callbacks recorded
struct Timed(LatencyObservations);

impl RouteServices for Timed {
    fn latency(&self) -> Option<&LatencyObservations> {
        Some(&self.0)
    }
}

// minute windows that answer the given tpm counts for every tpm key and nothing for the rpm ones
struct Windowed(Counts);

impl UsageWindows for Windowed {
    fn read(&self, key: &str) -> Result<Option<Counts>, WindowError> {
        Ok(key.contains(":tpm:").then(|| self.0.clone()))
    }

    fn write(&self, _key: &str, _counts: &Counts, _ttl_seconds: i64) -> Result<(), WindowError> {
        Ok(())
    }
}

impl RouteServices for Windowed {
    fn usage(&self) -> Option<&(dyn UsageWindows + Send + Sync)> {
        Some(self)
    }
}

// a router whose v2 counters hold this minute's windows
struct CountedV2(UsageV2Accounting<RoutingStateStore>);

impl RouteServices for CountedV2 {
    fn usage_v2(&self) -> Option<&UsageV2Accounting<RoutingStateStore>> {
        Some(&self.0)
    }
}

// a router whose cost map recorded its successes
struct Priced(CostRouter<WindowCounters<RoutingStateStore>>);

impl RouteServices for Priced {
    fn cost(&self) -> Option<&CostRouter<WindowCounters<RoutingStateStore>>> {
        Some(&self.0)
    }
}

fn stateful_pool() -> Vec<DeploymentSpec> {
    group_and_ids(&[("gpt-4o", "a"), ("gpt-4o", "b")])
}

// counters over one in-memory tier, and over the store every instance pushes to when there is one
fn window_counters(
    values: &Arc<RoutingValueStore>,
    shared: Option<&Arc<RoutingStateStore>>,
) -> Arc<RouterCounters<RoutingStateStore>> {
    let settings = CounterSettings {
        sync_interval: None,
        default_sync_interval: Duration::from_millis(100),
        should_batch_redis_writes: false,
    };
    Arc::new(RouterCounters::new(
        settings,
        Arc::clone(values),
        shared.map(Arc::clone),
    ))
}

// The strategy's pick over the pool for one gpt-4o request, under each seed in turn
async fn seeded_picks(
    routing: RoutingStrategy,
    services: &dyn RouteServices,
    deployments: &[DeploymentSpec],
) -> Vec<usize> {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (limits, params) = (NoLimits, Providers::Unknown);
    let route = route_context(&request, services, &limits, &params);
    let strategy = Strategy::of(routing).unwrap();
    let resolution = Resolution {
        strategy: routing,
        selector: None,
        source: ResolutionSource::Default,
        bound: false,
        ignored_override: None,
    };
    let mut picks = Vec::new();
    for seed in 0..SEEDS {
        let mut dispatch = StrategyDispatch::new(routing, None).unwrap();
        let context = strategy_context(deployments, &route, &mut dispatch, &resolution);
        let mut random = StdRng::seed_from_u64(seed);
        picks.push(select(strategy, context, &mut random).await.unwrap());
    }
    picks
}

fn every(index: usize) -> Vec<usize> {
    vec![index; usize::try_from(SEEDS).unwrap()]
}

#[tokio::test]
async fn stateful_least_busy_picks_the_fewest_calls_in_flight() {
    let service = Arc::new(LeastBusy {
        local: in_flight_store(),
        shared: None,
    });
    count_in_flight(&service, "a", 2);
    count_in_flight(&service, "b", 1);
    let pool = stateful_pool();
    let counted = seeded_picks(RoutingStrategy::LeastBusy, &Counted(service), &pool).await;
    assert_eq!(counted, every(1));
    let cold = seeded_picks(RoutingStrategy::LeastBusy, &NoServices, &pool).await;
    assert_eq!(cold, every(0));
}

// the samples the success callback records for gpt-4o calls that took the given seconds each
fn recorded_latencies(calls: &[(&str, i64)]) -> LatencyObservations {
    let samples =
        LatencyObservations::new(LatencySettings::default(), Arc::new(|| 0.0_f64)).unwrap();
    let channels = RequestChannels {
        litellm_metadata: Channel::Absent,
        metadata: Channel::Present(Some("gpt-4o")),
    };
    for &(id, seconds) in calls {
        let event = LatencySuccess {
            call_type: None,
            channels,
            deployment_id: Some(id),
            stream: false,
            start_time: Decimal::ZERO,
            end_time: Decimal::from(seconds),
            completion_start_time: None,
            usage: None,
        };
        samples.record_success(&event).unwrap();
    }
    samples
}

#[tokio::test]
async fn stateful_latency_picks_the_lowest_recorded_latency() {
    let samples = recorded_latencies(&[("a", 5_i64), ("b", 1_i64)]);
    let pool = stateful_pool();
    let timed = seeded_picks(RoutingStrategy::LatencyBasedRouting, &Timed(samples), &pool).await;
    assert_eq!(timed, every(1));
    let cold = seeded_picks(RoutingStrategy::LatencyBasedRouting, &NoServices, &pool).await;
    assert!(cold.contains(&0) && cold.contains(&1), "{cold:?}");
}

#[tokio::test]
async fn stateful_usage_picks_the_lowest_minute_usage() {
    let counts = Counts::from([("a".to_owned(), 50_i64), ("b".to_owned(), 10_i64)]);
    let pool = stateful_pool();
    let windowed = seeded_picks(RoutingStrategy::UsageBasedRouting, &Windowed(counts), &pool).await;
    assert_eq!(windowed, every(1));
    let cold = seeded_picks(RoutingStrategy::UsageBasedRouting, &NoServices, &pool).await;
    assert_eq!(cold, every(0));
}

#[tokio::test]
async fn stateful_usage_v2_picks_the_lowest_counted_usage() {
    let pool = stateful_pool();
    let accounting = UsageV2Accounting {
        counters: window_counters(&Arc::new(in_flight_store()), None),
        ttl: Duration::from_secs(60),
    };
    let keys = CounterKeys::for_deployments(&pool, Utc::now()).unwrap();
    let busy = keys.tpm.first().unwrap();
    accounting
        .counters
        .increment_window_value(busy.as_ref(), Decimal::from(100_i64), accounting.ttl)
        .await
        .unwrap();
    let counted = seeded_picks(
        RoutingStrategy::UsageBasedRoutingV2,
        &CountedV2(accounting),
        &pool,
    )
    .await;
    assert_eq!(counted, every(1));
    let cold = seeded_picks(RoutingStrategy::UsageBasedRoutingV2, &NoServices, &pool).await;
    assert!(cold.contains(&0) && cold.contains(&1), "{cold:?}");
}

// another instance counts 100 tokens on the window and pushes them through the shared store
async fn push_from_elsewhere(shared: &Arc<RoutingStateStore>, window: &RouteKey) {
    let elsewhere = window_counters(&Arc::new(in_flight_store()), Some(shared));
    elsewhere
        .increment_window_value(
            window.as_ref(),
            Decimal::from(100_i64),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(elsewhere.sync_with_redis().await);
}

// a window another instance pushed through the shared store counts here, where memory never held it
#[tokio::test]
async fn stateful_usage_v2_counts_a_window_only_the_shared_store_holds() {
    let server = FakeRedis::start().await;
    let shared = Arc::new(shared_store(&server));
    let pool = stateful_pool();
    let keys = CounterKeys::for_deployments(&pool, Utc::now()).unwrap();
    push_from_elsewhere(&shared, keys.tpm.first().unwrap()).await;
    let here = CountedV2(UsageV2Accounting {
        counters: window_counters(&Arc::new(in_flight_store()), Some(&shared)),
        ttl: Duration::from_secs(60),
    });
    let counted = seeded_picks(RoutingStrategy::UsageBasedRoutingV2, &here, &pool).await;
    assert_eq!(counted, every(1));
}

// a window the store lacked at the first pick is not asked of it again inside the batch expiry, so a later push stays unseen
#[tokio::test]
async fn stateful_usage_v2_asks_the_store_for_a_missed_window_once_per_expiry() {
    let server = FakeRedis::start().await;
    let shared = Arc::new(shared_store(&server));
    let pool = stateful_pool();
    let keys = CounterKeys::for_deployments(&pool, Utc::now()).unwrap();
    let here = CountedV2(UsageV2Accounting {
        counters: window_counters(&Arc::new(in_flight_store()), Some(&shared)),
        ttl: Duration::from_secs(60),
    });
    let first = seeded_picks(RoutingStrategy::UsageBasedRoutingV2, &here, &pool).await;
    assert!(first.contains(&0) && first.contains(&1), "{first:?}");
    push_from_elsewhere(&shared, keys.tpm.first().unwrap()).await;
    let second = seeded_picks(RoutingStrategy::UsageBasedRoutingV2, &here, &pool).await;
    assert_eq!(second, first);
}

// equal mirrored prices rank in the cost map's first-observation order, which only a recorded success changes
#[tokio::test]
async fn stateful_cost_ranks_in_the_recorded_order() {
    let values = Arc::new(in_flight_store());
    let windows = WindowCounters {
        counters: window_counters(&values, None),
        values,
    };
    let router = CostRouter::new(windows, Arc::new(SystemTime::now));
    let success = CostSuccess {
        call_type: None,
        model_group: Some("gpt-4o"),
        deployment_id: Some("b"),
        total_tokens: 10,
    };
    router.record_success(&success).await;
    let pool = stateful_pool();
    let priced = seeded_picks(RoutingStrategy::CostBasedRouting, &Priced(router), &pool).await;
    assert_eq!(priced, every(1));
    let cold = seeded_picks(RoutingStrategy::CostBasedRouting, &NoServices, &pool).await;
    assert_eq!(cold, every(0));
}

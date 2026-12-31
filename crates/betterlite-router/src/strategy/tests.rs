#![cfg(test)]

use std::iter;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use rand::RngExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::cost_routing::service::{CostRouter, SuccessEvent as CostEvent};
use crate::cost_routing::window::WindowCounters;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::latency_observations::{
    LatencyObservations,
    event::{Channel, RequestChannels, SuccessEvent},
    settings::Settings,
};
use crate::least_busy::{LeastBusy, identity::request_count_key};
use crate::router_core::candidates::weights;
use crate::router_core::services::{RouteServices, StoredCosts, UsageV2};
use crate::router_core::tests::support::{
    Counted, NoLimits, NoServices, Providers, deployment, in_flight_store, route_context,
    route_request, strategy_context,
};
use crate::router_observations::counter::CounterSink as _;
use crate::routing_state::{Settings as CounterSettings, counter::RouterCounters};
use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::RoutingValueStore;
use crate::simple_shuffle::{pick, scoped};
use crate::static_eligibility::request::RequestFacts;
use crate::strategy::{Strategy, select};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::{Resolution, ResolutionSource};
use crate::usage_routing::window::{UsageWindows, window_keys};
use crate::usage_v2_accounting::keys::window_keys as v2_keys;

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

struct Recorded {
    latency: LatencyObservations,
    usage: Arc<RoutingValueStore>,
    accounting: UsageV2,
    cost: StoredCosts,
}

impl RouteServices for Recorded {
    fn latency(&self) -> Option<&LatencyObservations> {
        Some(&self.latency)
    }

    fn usage_time(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }

    fn usage(&self) -> Option<&(dyn UsageWindows + Send + Sync)> {
        Some(self.usage.as_ref())
    }

    fn usage_v2(&self) -> Option<&UsageV2> {
        Some(&self.accounting)
    }

    fn cost(&self) -> Option<&StoredCosts> {
        Some(&self.cost)
    }
}

fn recorded() -> Recorded {
    let store = Arc::new(in_flight_store());
    let ttl = Duration::from_secs(60);
    let counters = Arc::new(RouterCounters::<RoutingStateStore>::new(
        CounterSettings {
            sync_interval: None,
            default_sync_interval: ttl,
            should_batch_redis_writes: false,
        },
        Arc::clone(&store),
        None,
    ));
    let windows = WindowCounters {
        counters: Arc::clone(&counters),
        values: Arc::clone(&store),
    };
    Recorded {
        latency: LatencyObservations::new(Settings::default(), Arc::new(|| 0.0_f64)).unwrap(),
        usage: store,
        accounting: UsageV2 { counters, ttl },
        cost: CostRouter::new(windows, Arc::new(|| SystemTime::UNIX_EPOCH)),
    }
}

async fn positions(
    strategy: RoutingStrategy,
    services: &dyn RouteServices,
    pool: &[DeploymentSpec],
) -> Vec<usize> {
    let facts = RequestFacts::default();
    let request = route_request("alias", &facts);
    let route = route_context(&request, services, &NoLimits, &Providers::Unknown);
    let mut dispatch = StrategyDispatch::new(strategy, None).unwrap();
    let resolution = Resolution {
        strategy,
        selector: dispatch.state().selector.map(|selector| selector.id),
        source: ResolutionSource::Default,
        bound: false,
        ignored_override: None,
    };
    let mut random = StdRng::seed_from_u64(SEED);
    let mut answers = Vec::new();
    for _draw in 0..12_usize {
        let mut context = strategy_context(pool, &route, &mut dispatch, &resolution);
        context.model_group = "chat";
        let picked = select(Strategy::of(strategy).unwrap(), context, &mut random)
            .await
            .unwrap();
        answers.push(picked);
    }
    answers
}

async fn check_choices(
    strategy: RoutingStrategy,
    services: &dyn RouteServices,
    pool: &[DeploymentSpec],
) {
    let mut random = StdRng::seed_from_u64(SEED);
    let cold = match strategy {
        RoutingStrategy::LatencyBasedRouting | RoutingStrategy::UsageBasedRoutingV2 => {
            iter::repeat_with(|| random.random_range(0..pool.len()))
                .take(12)
                .collect()
        }
        RoutingStrategy::LeastBusy
        | RoutingStrategy::UsageBasedRouting
        | RoutingStrategy::CostBasedRouting => vec![0; 12],
        RoutingStrategy::SimpleShuffle
        | RoutingStrategy::Lar1
        | RoutingStrategy::ProviderBudgetRouting => panic!("no selector"),
    };
    assert_eq!(positions(strategy, &NoServices, pool).await, cold);
    assert_eq!(positions(strategy, services, pool).await, vec![1; 12]);
}

#[tokio::test]
async fn stateful_least_busy() {
    let service = Arc::new(LeastBusy {
        local: in_flight_store(),
        shared: None,
    });
    let key = request_count_key("chat", "a").unwrap();
    assert!(service.add_local(&key, 1).is_none());
    let pool = [weighted("a", 1), weighted("b", 1)];
    check_choices(RoutingStrategy::LeastBusy, &Counted(service), &pool).await;
}

#[tokio::test]
async fn stateful_latency() {
    let services = recorded();
    let event = SuccessEvent {
        call_type: None,
        channels: RequestChannels {
            metadata: Channel::Present(Some("chat")),
            litellm_metadata: Channel::Absent,
        },
        deployment_id: Some("a"),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::TEN,
        completion_start_time: None,
        usage: None,
    };
    services.latency.record_success(&event).unwrap();
    services
        .latency
        .record_success(&SuccessEvent {
            deployment_id: Some("b"),
            end_time: Decimal::ONE,
            ..event
        })
        .unwrap();
    let pool = [weighted("a", 1), weighted("b", 1)];
    check_choices(RoutingStrategy::LatencyBasedRouting, &services, &pool).await;
}

#[tokio::test]
async fn stateful_usage() {
    let services = recorded();
    let counts = [("a".to_owned(), 15_i64), ("b".to_owned(), 6_i64)]
        .into_iter()
        .collect();
    let (tokens, _requests) = window_keys("chat", services.usage_time());
    services.usage.write(&tokens, &counts, 60).unwrap();
    let pool = [weighted("a", 1), weighted("b", 1)];
    check_choices(RoutingStrategy::UsageBasedRouting, &services, &pool).await;
}

#[tokio::test]
async fn stateful_usage_v2() {
    let services = recorded();
    let usage = &services.accounting;
    let keys = v2_keys("a", "openai/a", services.usage_time());
    usage
        .counters
        .increment_window_value(&keys.tpm, Decimal::TEN, usage.ttl)
        .await
        .unwrap();
    let pool = [weighted("a", 1), weighted("b", 1)];
    check_choices(RoutingStrategy::UsageBasedRoutingV2, &services, &pool).await;
}

#[tokio::test]
async fn stateful_usage_order() {
    let services = recorded();
    let (tokens, _requests) = window_keys("chat", services.usage_time());
    let tied = [("b".to_owned(), 1_i64), ("a".to_owned(), 1_i64)]
        .into_iter()
        .collect();
    services.usage.write(&tokens, &tied, 60).unwrap();
    let pool = [weighted("a", 1), weighted("b", 1)];
    check_choices(RoutingStrategy::UsageBasedRouting, &services, &pool).await;
}

#[tokio::test]
async fn stateful_usage_v2_rpm() {
    let services = recorded();
    let usage = &services.accounting;
    let keys = v2_keys("a", "openai/a", services.usage_time());
    usage.counters.write(&keys.rpm, 1, Some(usage.ttl));
    let restricted = deployment("chat", "a", &[("rpm", Json::Number(Number::from(2_i64)))]);
    let pool = [restricted, weighted("b", 1)];
    check_choices(RoutingStrategy::UsageBasedRoutingV2, &services, &pool).await;
}

#[tokio::test]
async fn stateful_cost() {
    let services = recorded();
    services
        .cost
        .record_success(&CostEvent {
            call_type: None,
            model_group: Some("chat"),
            deployment_id: Some("a"),
            total_tokens: 9,
        })
        .await;
    let price = |value: i64| Json::Number(Number::from(value));
    let pool = [
        deployment(
            "chat",
            "a",
            &[("input_cost_per_token", price(1)), ("tpm", price(8))],
        ),
        deployment("chat", "b", &[("input_cost_per_token", price(2))]),
        deployment("chat", "c", &[("input_cost_per_token", price(3))]),
    ];
    check_choices(RoutingStrategy::CostBasedRouting, &services, &pool).await;
}

#![cfg(test)]

use std::iter;

use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde_json::Number;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::weights;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, deployment, route_context, route_request, strategy_context,
};
use crate::simple_shuffle::{pick, scoped};
use crate::static_eligibility::request::RequestFacts;
use crate::strategy::{Strategy, select};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::{Resolution, ResolutionSource};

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

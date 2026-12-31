use std::sync::Arc;

use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::latency_observations::LatencyObservations;
use crate::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use crate::latency_observations::settings::Settings;
use crate::router_core::services::RouteServices;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, group_and_ids, route_context, route_request, strategy_context,
};
use crate::static_eligibility::request::RequestFacts;
use crate::strategy::{Strategy, select};
use crate::strategy_dispatch::args::{LatencyArgs, SelectorArgs};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::{Resolution, ResolutionSource};

use super::SEED;

const IDS: [&str; 2] = ["first", "second"];

struct Sampled(Arc<LatencyObservations>);

impl RouteServices for Sampled {
    fn latency(&self) -> Option<Arc<LatencyObservations>> {
        Some(Arc::clone(&self.0))
    }
}

async fn picked(services: &dyn RouteServices, deployments: &[DeploymentSpec]) -> usize {
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let route = route_context(&request, services, &NoLimits, &Providers::Unknown);
    let mut dispatch = StrategyDispatch::new(
        RoutingStrategy::LatencyBasedRouting,
        Some(SelectorArgs::Latency(LatencyArgs::default())),
    )
    .unwrap();
    let resolution = Resolution {
        strategy: RoutingStrategy::LatencyBasedRouting,
        selector: None,
        source: ResolutionSource::Default,
        bound: false,
        ignored_override: None,
    };
    let context = strategy_context(deployments, &route, &mut dispatch, &resolution);
    let mut random = StdRng::seed_from_u64(SEED);
    select(Strategy::LatencyBasedRouting, context, &mut random)
        .await
        .unwrap()
}

fn record(service: &LatencyObservations, deployment_id: &str, seconds: i64) {
    let event = SuccessEvent {
        call_type: None,
        channels: RequestChannels {
            litellm_metadata: Channel::Present(Some("gpt-4o")),
            metadata: Channel::Absent,
        },
        deployment_id: Some(deployment_id),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::from(seconds),
        completion_start_time: None,
        usage: None,
    };
    service.record_success(&event).unwrap();
}

// the seed fixes the unseen draw, so only the samples the services hand over can move the pick to the other deployment
#[tokio::test]
async fn latency_selector_ranks_by_the_samples_the_route_services_hold() {
    let deployments = group_and_ids(&[("gpt-4o", IDS[0]), ("gpt-4o", IDS[1])]);
    let unseen = picked(&NoServices, &deployments).await;
    let faster = usize::from(unseen == 0);
    let clock = Arc::new(|| 1_700_000_000.0_f64);
    let service = Arc::new(LatencyObservations::new(Settings::default(), clock).unwrap());
    record(&service, IDS[faster], 1_i64);
    record(&service, IDS[unseen], 10_i64);
    assert_eq!(picked(&Sampled(service), &deployments).await, faster);
}

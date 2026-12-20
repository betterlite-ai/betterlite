#![cfg(test)]

use crate::context::{RouteStage, STAGE_FLAGS, run};
use crate::router_core::candidates::CandidateSet;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, deployment, route_context, route_request,
};
use crate::static_eligibility::request::RequestFacts;

// the messages stream fallback wraps a provider call after it fails, so its stage is configured and keeps the pool
#[tokio::test]
async fn the_native_stream_stage_hands_the_pool_through() {
    let configured = STAGE_FLAGS
        .iter()
        .any(|(stage, flag)| *stage == RouteStage::NativeStreamFallback && *flag);
    assert!(configured);
    let facts = RequestFacts::default();
    let request = route_request("gpt-4o", &facts);
    let (services, limits, params) = (NoServices, NoLimits, Providers::Unknown);
    let route = route_context(&request, &services, &limits, &params);
    let pool = CandidateSet {
        deployments: vec![deployment("gpt-4o", "a", &[])],
    };
    let returned = run(RouteStage::NativeStreamFallback, pool.clone(), &route)
        .await
        .expect("the native stream stage passes the pool through");
    assert_eq!(returned, pool);
}

use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts as _};
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{configured, installed, key, two_deployments};
use crate::app::inference::user_router::passthrough::CallerRouters;
use crate::app::pass_through::llm_pipeline::LlmPipelinePorts;

fn source() -> String {
    let dead = SocketAddr::from(([127, 0, 0, 1], 9));
    two_deployments(dead, dead)
}

#[rstest]
#[case::with_a_router(true)]
#[case::without_a_router(false)]
#[tokio::test]
async fn ports_build_the_router_hop_only_with_a_router(#[case] install: bool) {
    let state = if install {
        installed(&source())
    } else {
        configured(&source())
    };
    let ports = LlmPipelinePorts::new(&state).unwrap();
    assert_eq!(ports.router_hop.is_some(), install);
}

#[tokio::test]
async fn ports_hand_the_pipeline_the_one_hooks_adapter() {
    let state = configured(&source());
    let ports = LlmPipelinePorts::new(&state).unwrap();
    assert!(Arc::ptr_eq(&ports.hooks, &ports.processor.processor.hooks));
}

#[tokio::test]
async fn ports_hand_the_pipeline_a_user_router_that_reads_user_config() {
    let state = configured(&source());
    let ports = LlmPipelinePorts::new(&state).unwrap();
    let users = CallerRouters {
        source: Arc::clone(&ports.processor.processor.users),
        caller: Arc::new(key()),
    };
    let refusal = users
        .for_config(Json::List(Vec::new()))
        .await
        .err()
        .unwrap();
    let UserConfigRefusal::Invalid { param, .. } = refusal else {
        panic!("a list is the caller's fault, not a failed build");
    };
    assert_eq!(param.as_deref(), Some("user_config"));
}

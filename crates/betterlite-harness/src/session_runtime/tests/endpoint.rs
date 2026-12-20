use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::{
    RunningEndpoint as _, SessionEndpoints as _, UsageCounters,
};
use crate::types::{Harness, Usage};

use super::support::{
    EndpointLog, Recording, build, config, connects, request, served_endpoints, settings,
};

#[tokio::test]
async fn the_production_starter_serves_loopback_and_stops_it() {
    let endpoints = served_endpoints();
    let mut running = endpoints.open(request(Some("gpt-4o"))).await.unwrap();
    let access = running.access();
    assert_eq!(access.url, format!("http://127.0.0.1:{}", access.port));
    assert_ne!(access.port, 0);
    assert_eq!(access.model.as_deref(), Some("gpt-4o"));
    assert!(!access.token.expose_secret().is_empty());
    assert_eq!(running.usage_counters(), UsageCounters::default());
    assert!(connects(access.port).await);
    running
        .server
        .endpoint
        .record(Some("gpt-4o"), 3, 4, Some(Decimal::new(15, 1)));
    assert_eq!(
        running.usage_counters(),
        UsageCounters {
            usage: Usage {
                input_tokens: 3,
                output_tokens: 4,
                calls: 1
            },
            cost: Decimal::new(15, 1)
        }
    );
    running.stop().await.unwrap();
    assert!(!connects(access.port).await);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_session_publishes_the_endpoint_access_and_clears_it_on_close() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    assert!(session.ctx.endpoint.is_none());
    session.start().await.unwrap();
    let access = session.ctx.endpoint.as_ref().unwrap();
    assert_eq!(access.url, "http://127.0.0.1:41234");
    assert_eq!(access.port, 41_234);
    assert_eq!(access.model.as_deref(), Some("gpt-4o"));
    assert!(!access.token.expose_secret().is_empty());
    session.close().await;
    assert!(session.ctx.endpoint.is_none());
}

#[tokio::test]
async fn a_session_without_a_model_endpoint_keeps_the_context_free_of_one() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    assert_eq!(endpoints.opens(), 0);
    assert!(session.ctx.endpoint.is_none());
    session.close().await;
    assert!(session.ctx.endpoint.is_none());
}

#[tokio::test]
async fn a_session_starts_the_production_endpoint_and_stops_it_on_close() {
    let recording = Recording::default();
    let mut session = AsyncSession::new(
        config(Harness::ClaudeCode, settings()),
        recording.handler(),
        served_endpoints(),
        None,
        true,
    )
    .unwrap();
    session.start().await.unwrap();
    let port = session.ctx.endpoint.as_ref().unwrap().port;
    assert!(connects(port).await);
    session.close().await;
    assert!(session.ctx.endpoint.is_none());
    assert!(!connects(port).await);
}

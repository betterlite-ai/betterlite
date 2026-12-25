use super::support::{Setup, harness};
use crate::api::realtime_websocket_route::SessionEnd;

// a denied model closes 1008 with the first 120 characters of the denial, never accepts and never reaches the pre-call
#[tokio::test]
async fn realtime_model_denied_403_closes_with_the_cut_denial() {
    let route = harness(Setup {
        denial: Some("x".repeat(130)),
        failure: None,
        end: SessionEnd::default(),
    });
    route.handshake("/v1/realtime?model=realtime-b", &[]).await;
    assert_eq!(
        route.entries(),
        [
            "authorize realtime-b".to_owned(),
            format!("close 1008 {}", "x".repeat(120)),
            "release budget".to_owned(),
            "release parallel none".to_owned(),
        ]
    );
    assert!(route.sessions().is_empty());
}

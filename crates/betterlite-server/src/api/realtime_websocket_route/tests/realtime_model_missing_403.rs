use rstest::rstest;

use super::support::{Setup, harness};

// no model and no transcription intent closes 1008 before accept, then releases budget and the slot once each
#[rstest]
#[case::no_intent("/v1/realtime")]
#[case::conversation("/v1/realtime?intent=conversation")]
#[tokio::test]
async fn realtime_model_missing_403_closes_before_accept(#[case] path: &str) {
    let route = harness(Setup::default());
    route.handshake(path, &[]).await;
    assert_eq!(
        route.entries(),
        [
            "close 1008 model query parameter is required",
            "release budget",
            "release parallel none",
        ]
    );
    assert!(route.pre_calls().is_empty());
}

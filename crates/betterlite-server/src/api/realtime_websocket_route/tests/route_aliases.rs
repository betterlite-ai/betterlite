use rstest::rstest;

use super::support::{SESSION_CREATED, Setup, harness};

// each of the three decorators reaches the one handler, which accepts and relays the provider's first event
#[rstest]
#[case::realtime("/realtime?model=realtime-a")]
#[case::versioned("/v1/realtime?model=realtime-a")]
#[case::openai("/openai/v1/realtime?model=realtime-a")]
#[tokio::test]
async fn route_aliases_each_run_one_session(#[case] path: &str) {
    let route = harness(Setup::default());
    route.handshake(path, &[]).await;
    assert_eq!(route.entries()[1], "accept None");
    assert_eq!(route.entries()[4], format!("send {SESSION_CREATED}"));
    assert_eq!(route.sessions().len(), 1);
    assert_eq!(route.pre_calls()[0].uri, path);
}

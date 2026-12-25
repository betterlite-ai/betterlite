use betterlite_core::api::realtime_websocket_route::session_end::SessionLogged;
use rstest::rstest;

use super::support::{Setup, harness};
use crate::api::realtime_websocket_route::SessionEnd;

const SESSION: &str = "/v1/realtime?model=realtime-a";

// a logged success settled both, a logged failure released the slot, and nothing logged leaves both for finally
#[rstest]
#[case::success_logged(true, false, &[])]
#[case::success_and_failure_logged(true, true, &[])]
#[case::failure_logged(false, true, &["release budget"])]
#[case::nothing_logged(false, false, &["release budget", "release parallel call-1"])]
#[tokio::test]
async fn slot_release_follows_the_logged_keys(
    #[case] success: bool,
    #[case] failure: bool,
    #[case] releases: &[&str],
) {
    let route = harness(Setup {
        denial: None,
        failure: None,
        end: SessionEnd {
            logged: SessionLogged { success, failure },
            failure: None,
        },
    });
    route.handshake(SESSION, &[]).await;
    assert_eq!(route.entries()[5..], *releases);
}

// a cancelled pre-call frees only the parallel slot and ends the route without a close or a session
#[tokio::test]
async fn slot_release_after_a_cancelled_pre_call_frees_only_the_slot() {
    let route = harness(Setup::default());
    route.cancellation.cancel();
    route.handshake(SESSION, &[]).await;
    assert_eq!(
        route.entries(),
        [
            "authorize realtime-a",
            "accept None",
            "release parallel none"
        ]
    );
    assert!(route.sessions().is_empty());
}

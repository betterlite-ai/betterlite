use rstest::rstest;

use super::support::{entries, recorded};
use crate::api::realtime_websocket_route::{
    MODEL_REQUIRED_REASON, RealtimeQuery, Rejection, reject_session,
};

// no model and no transcription intent leaves nothing to authorize, so the route rejects before accept
#[rstest]
#[case::no_intent("")]
#[case::conversation("intent=conversation")]
#[case::other_keys("ignored=x&guardrails=first")]
fn without_a_model_there_is_no_route_model(#[case] query: &str) {
    assert_eq!(RealtimeQuery::parse(query).route_model(), None);
}

// the attempted close carries the reason, then the budget and the parallel slot are released once each
#[tokio::test]
async fn the_rejection_closes_1008_then_releases_budget_and_parallel() {
    let (mut socket, releases, journal) = recorded();
    reject_session(&mut socket, &releases, Rejection::ModelMissing)
        .await
        .unwrap();
    assert_eq!(
        entries(&journal),
        [
            format!("close 1008 {MODEL_REQUIRED_REASON}"),
            String::from("budget"),
            String::from("parallel"),
        ]
    );
}

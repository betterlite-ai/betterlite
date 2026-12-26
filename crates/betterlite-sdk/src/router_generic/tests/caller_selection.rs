use std::sync::Arc;

use betterlite_auth::resolved_key::auth::readers::team_id;

use super::support::{Harness, VIDEO, harness, lock, text};
use super::video_request;
use crate::router_call_contract::GenericRequest;
use crate::router_completion::tests::caller_selection::team_caller;

// the team of the key each deployment pick was handed, in pick order
fn picked_teams(test_harness: &Harness) -> Vec<Option<String>> {
    lock(&test_harness.fakes.routing.callers)
        .iter()
        .map(|caller| caller.as_ref().and_then(team_id).map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn caller_reaches_the_first_attempt_the_fallback_hop_and_the_hop_checks() {
    let test_harness = harness();
    test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args: video_request(),
            logging: None,
            caller: Some(Arc::new(team_caller())),
        })
        .await
        .expect("the first attempt answers");
    let run = lock(&test_harness.fakes.fallbacks.runs)[0].run.clone();
    let run_team = run.caller.as_deref().and_then(team_id).map(str::to_owned);
    assert_eq!(run_team, Some(String::from("team-a")));
    let attempt = Arc::clone(&lock(&test_harness.fakes.fallbacks.runs)[0].attempt);
    let mut hop = run.request;
    hop.insert(String::from("model"), text("video-backup"));
    attempt.call(hop).await.expect("the fallback hop answers");
    assert_eq!(
        picked_teams(&test_harness),
        vec![Some(String::from("team-a")); 2]
    );
}

#[tokio::test]
async fn caller_stays_off_a_call_that_was_given_none() {
    let test_harness = harness();
    test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args: video_request(),
            logging: None,
            caller: None,
        })
        .await
        .expect("the first attempt answers");
    assert_eq!(picked_teams(&test_harness), vec![None]);
    assert!(
        lock(&test_harness.fakes.fallbacks.runs)[0]
            .run
            .caller
            .is_none()
    );
}

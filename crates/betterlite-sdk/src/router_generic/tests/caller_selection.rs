use std::sync::Arc;

use betterlite_auth::resolved_key::auth::readers::team_id;

use super::support::{GROUP, Harness, VIDEO, harness, lock, request, text};
use super::{executor, video_request};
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
    assert!(Arc::ptr_eq(
        &attempt.caller().unwrap(),
        run.caller.as_ref().unwrap()
    ));
    let mut hop = run.request;
    hop.insert(String::from("model"), text("video-backup"));
    attempt.call(hop).await.expect("the fallback hop answers");
    assert_eq!(
        picked_teams(&test_harness),
        vec![Some(String::from("team-a")); 2]
    );
}

#[tokio::test]
async fn caller_is_available_to_the_stream_launcher_after_the_initial_walk() {
    let test_harness = harness();
    let caller = Arc::new(team_caller());
    let response_call = GenericRequest {
        call_type: String::from("aresponses"),
        args: request(&[("model", text(GROUP)), ("input", text("hello"))]),
        logging: None,
        caller: Some(Arc::clone(&caller)),
    };
    let wrapper = Arc::clone(&test_harness.fakes.attempt);
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), Some(wrapper), response_call)
        .await
        .unwrap();
    let runs = lock(&test_harness.fakes.fallbacks.runs);
    let retained = runs[0].attempt.caller().unwrap();
    assert!(Arc::ptr_eq(&retained, &caller));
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
    let runs = lock(&test_harness.fakes.fallbacks.runs);
    assert!(runs[0].run.caller.is_none());
    assert!(runs[0].attempt.caller().is_none());
}

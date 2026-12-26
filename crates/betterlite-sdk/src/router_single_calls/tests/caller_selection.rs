use std::sync::Arc;

use betterlite_auth::resolved_key::auth::readers::team_id;

use super::support::{Harness, deployment, lock, request, settings, text};
use crate::router_completion::tests::caller_selection::team_caller;
use crate::router_completion::types::AttemptScope;
use crate::router_single_calls::AsyncCall;

// the team of the key each deployment pick was handed, in pick order
fn picked_teams(harness: &Harness) -> Vec<Option<String>> {
    lock(&harness.routing.selections)
        .iter()
        .map(|record| record.caller.as_ref().and_then(team_id).map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn caller_reaches_the_first_attempt_the_fallback_hop_and_the_hop_checks() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    let scope = AttemptScope {
        logging: None,
        caller: Some(Arc::new(team_caller())),
    };
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &scope,
        )
        .await
        .expect("the first attempt answers");
    let run = lock(&harness.fallbacks.runs)[0].clone();
    let run_team = run.caller.as_deref().and_then(team_id).map(str::to_owned);
    assert_eq!(run_team, Some(String::from("team-a")));
    let attempt = Arc::clone(&lock(&harness.fallbacks.attempts)[0]);
    let mut hop = run.request;
    hop.insert(String::from("model"), text("embed-backup"));
    attempt.call(hop).await.expect("the fallback hop answers");
    assert_eq!(
        picked_teams(&harness),
        vec![Some(String::from("team-a")); 2]
    );
}

#[tokio::test]
async fn caller_stays_off_a_call_that_was_given_none() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the first attempt answers");
    assert_eq!(picked_teams(&harness), vec![None]);
    assert!(lock(&harness.fallbacks.runs)[0].caller.is_none());
}

use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::support::{
    Harness, chat_request, chat_stream, chunk, deployment, lock, settings, settle, text,
};

pub(crate) fn team_caller() -> UserAPIKeyAuth {
    let fields = serde_json::from_str(r#"{"team_id":"team-a"}"#).expect("the key fields parse");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller builds")
}

// the team of the key each deployment pick was handed, in pick order
fn picked_teams(harness: &Harness) -> Vec<Option<String>> {
    lock(&harness.routing.callers)
        .iter()
        .map(|caller| caller.as_ref().and_then(team_id).map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn caller_reaches_the_first_attempt_and_the_fallback_attempt() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let caller = team_caller();
    lock(&harness.async_target.queue).push_back(Ok(chat_stream(vec![chunk("hi")])));
    harness
        .router
        .acompletion(chat_request("group"), None, Some(&caller))
        .await
        .expect("the first attempt answers");
    let takeover = lock(&harness.streams.takeovers)[0].clone();
    takeover
        .attempt
        .call(takeover.run.request.clone())
        .await
        .expect("the fallback attempt answers");
    assert_eq!(
        picked_teams(&harness),
        vec![Some(String::from("team-a")); 2]
    );
}

#[tokio::test]
async fn caller_reaches_the_blocking_attempt() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let caller = team_caller();
    harness
        .router
        .completion(chat_request("group"), None, Some(&caller))
        .await
        .expect("the blocking attempt answers");
    assert_eq!(picked_teams(&harness), vec![Some(String::from("team-a"))]);
}

#[tokio::test]
async fn caller_reaches_the_silent_mirror() {
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("silent_model"), text("shadow"));
    let harness = Harness::new(settings(), picked);
    lock(&harness.routing.by_group)
        .insert(String::from("shadow"), deployment("shadow", "shadow-model"));
    let caller = team_caller();
    harness
        .router
        .acompletion(chat_request("group"), None, Some(&caller))
        .await
        .expect("the primary call answers");
    settle().await;
    assert_eq!(
        picked_teams(&harness),
        vec![Some(String::from("team-a")); 2]
    );
}

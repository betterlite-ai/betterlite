#![cfg(test)]

use crate::api::video_router_calls::tests::users::{UserPorts, assert_refused, refusing};
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::tests::support::{Trace, context};
use crate::dispatch::video_content::tests::{request, user_job};
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::{CallResult, Operation};
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use std::sync::Arc;
use std::time::SystemTime;

#[rstest]
#[case::direct(None,&["sdk-remix"])]
#[case::configured(Some("cinema"),&["router-remix","cinema"])]
#[case::team(Some("public"),&["router-remix","cinema"])]
#[case::specific(Some("sora"),&["router-remix","sora"])]
#[tokio::test]
async fn video_entry_behavior(#[case] model: Option<&str>, #[case] steps: &[&str]) {
    let trace = Trace::default();
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let result = dispatch
        .execute(
            Operation::VideoRemix(request(&trace, model)),
            &context(None, SystemTime::UNIX_EPOCH),
        )
        .await
        .unwrap();
    assert!(matches!(result,CallResult::VideoRemix(video) if video=="new"));
    assert_eq!(trace.steps(), steps);
}

#[rstest]
#[case::router_error("fails",404,&["router-remix","fails"])]
#[case::not_found("private",400,&[])]
#[tokio::test]
async fn remix_failure(#[case] model: &str, #[case] expected: u16, #[case] steps: &[&str]) {
    let trace = Trace::default();
    let failure = super::execute(
        request(&trace, Some(model)),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap_err();
    assert!(matches!(failure,DispatchError::Rejected{status,..} if status==expected));
    assert_eq!(trace.steps(), steps);
}

#[tokio::test]
async fn user_config_runs_remix_on_the_user_router() {
    let trace = Trace::default();
    let users = Arc::new(UserPorts::default());
    let video = super::execute(
        user_job(&trace, &users, Some("private")),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap();
    assert_eq!(video, JsonValue::from("user"));
    users.assert_ran("avideo_remix", "private");
    assert!(trace.steps().is_empty());
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_remix_with_its_status(
    #[values("invalid", "build")] kind: &str,
) {
    let trace = Trace::default();
    let users = refusing(kind);
    let failure = super::execute(
        user_job(&trace, &users, Some("private")),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap_err();
    assert_refused(failure, kind, &users);
    assert!(trace.steps().is_empty());
}

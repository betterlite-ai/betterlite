#![cfg(test)]

use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use crate::api::video_router_calls::tests::users::{UserPorts, assert_refused, refusing};
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::tests::support::{Trace, context};
use crate::dispatch::video_content::tests::{request, user_job};
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::{CallResult, Operation};

#[rstest]
#[case::no_model(None, JsonValue::from(0_usize), &["sdk-status"])]
#[case::empty(Some(""), JsonValue::from(0_usize), &["sdk-status"])]
#[case::configured(Some("cinema"), JsonValue::from("new"), &["router-status", "cinema"])]
#[case::unlisted(Some("other"), JsonValue::from("new"), &["router-status", "other"])]
#[tokio::test]
async fn status_plans_the_router_for_a_model(
    #[case] model: Option<&str>,
    #[case] expected: JsonValue,
    #[case] steps: &[&str],
) {
    let trace = Trace::default();
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let result = dispatch
        .execute(
            Operation::VideoStatus(request(&trace, model)),
            &context(None, SystemTime::UNIX_EPOCH),
        )
        .await
        .unwrap();
    assert!(matches!(result, CallResult::VideoStatus(video) if video == expected));
    assert_eq!(trace.steps(), steps);
}

// Router.avideo_status's error surfaces outside route_request's try, so the SDK function never runs after it
#[tokio::test]
async fn status_router_error() {
    let trace = Trace::default();
    let failure = super::execute(
        request(&trace, Some("fails")),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        failure,
        DispatchError::Rejected { status: 404, message, .. } if message == "gone"
    ));
    assert_eq!(trace.steps(), ["router-status", "fails"]);
}

#[tokio::test]
async fn user_config_runs_status_on_the_user_router() {
    let trace = Trace::default();
    let users = Arc::new(UserPorts::default());
    let video = super::execute(
        user_job(&trace, &users, Some("private")),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap();
    assert_eq!(video, JsonValue::from("user"));
    users.assert_ran("avideo_status", "private");
    assert!(trace.steps().is_empty());
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_status_with_its_status(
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

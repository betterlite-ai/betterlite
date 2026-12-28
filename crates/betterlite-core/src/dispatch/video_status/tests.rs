#![cfg(test)]

use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::tests::support::{Trace, context};
use crate::dispatch::video_content::tests::request;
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

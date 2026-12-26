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
#[case::no_model(None, JsonValue::from(0_usize), &["sdk-list"])]
#[case::empty(Some(""), JsonValue::from(0_usize), &["sdk-list"])]
#[case::configured(Some("cinema"), JsonValue::from("new"), &["router-list", "cinema"])]
#[case::team(Some("public"), JsonValue::from("new"), &["router-list", "cinema"])]
#[tokio::test]
async fn list_plans_direct_without_a_model(
    #[case] model: Option<&str>,
    #[case] expected: JsonValue,
    #[case] steps: &[&str],
) {
    let trace = Trace::default();
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let result = dispatch
        .execute(
            Operation::VideoList(request(&trace, model)),
            &context(None, SystemTime::UNIX_EPOCH),
        )
        .await
        .unwrap();
    assert!(matches!(result, CallResult::VideoList(video) if video == expected));
    assert_eq!(trace.steps(), steps);
}

// LiteLLM's list with an unknown model raises its not-found error instead of calling the router
#[rstest]
#[case::unknown("fails")]
#[case::listed("private")]
#[tokio::test]
async fn list_unknown_model_is_not_found(#[case] model: &str) {
    let trace = Trace::default();
    let failure = super::execute(
        request(&trace, Some(model)),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        failure,
        DispatchError::Rejected { status: 400, .. }
    ));
    assert!(trace.steps().is_empty());
}

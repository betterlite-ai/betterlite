#![cfg(test)]

use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::tests::support::{Trace, context};
use crate::dispatch::video_content::tests::request;
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::{CallResult, Operation};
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

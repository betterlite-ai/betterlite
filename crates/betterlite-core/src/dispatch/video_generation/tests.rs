#![cfg(test)]

use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use crate::api::video_router_calls::tests::users::{UserPorts, assert_refused, refusing};
use crate::api::video_router_calls::types::VideoUpload;
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::tests::support::{Trace, context};
use crate::dispatch::video_content::tests::{request, user_job};
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::{CallResult, Operation};

#[rstest]
#[case::configured("cinema", &["router-generation", "cinema"])]
#[case::team("public", &["router-generation", "cinema"])]
#[case::specific("sora", &["router-generation", "sora"])]
#[tokio::test]
async fn generation_routes_a_named_model(#[case] model: &str, #[case] steps: &[&str]) {
    let trace = Trace::default();
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let result = dispatch
        .execute(
            Operation::VideoGeneration(request(&trace, Some(model))),
            &context(None, SystemTime::UNIX_EPOCH),
        )
        .await
        .unwrap();
    assert!(matches!(result, CallResult::VideoGeneration(video) if video == "new"));
    assert_eq!(trace.steps(), steps);
}

// route_request indexes data["model"] for a generation, so no model and an unknown one never reach the SDK
#[rstest]
#[case::no_model(None)]
#[case::empty(Some(""))]
#[case::unknown(Some("fails"))]
#[case::listed(Some("private"))]
#[tokio::test]
async fn generation_without_a_route_is_not_found(#[case] model: Option<&str>) {
    let trace = Trace::default();
    let failure = super::execute(
        request(&trace, model),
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

#[tokio::test]
async fn generation_direct_keeps_the_upload() {
    let trace = Trace::default();
    let mut job = request(&trace, None);
    job.view = None;
    job.router = None;
    job.user_model = Some("sora-2".to_owned());
    job.uploads = vec![VideoUpload {
        field: "input_reference".to_owned(),
        filename: "frame.png".to_owned(),
        content_type: Some("image/png".to_owned()),
        bytes: vec![1, 2],
    }];
    let video = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap();
    assert_eq!(video, JsonValue::from(1_usize));
    assert_eq!(trace.steps(), ["sdk-generation"]);
}

#[tokio::test]
async fn generation_router_without_calls_is_internal() {
    let trace = Trace::default();
    let mut job = request(&trace, Some("cinema"));
    job.router = None;
    let failure = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        DispatchError::Rejected { status: 500, message, .. } if message.contains("avideo_generation")
    ));
    assert!(trace.steps().is_empty());
}

#[tokio::test]
async fn user_config_runs_generation_on_the_user_router() {
    let trace = Trace::default();
    let users = Arc::new(UserPorts::default());
    let video = super::execute(
        user_job(&trace, &users, Some("private")),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap();
    assert_eq!(video, JsonValue::from("user"));
    users.assert_ran("avideo_generation", "private");
    assert!(trace.steps().is_empty());
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_generation_with_its_status(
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

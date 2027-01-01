#![cfg(test)]

use std::sync::Arc;

use rstest::rstest;

use crate::api::video_router_calls::tests::users::{UserPorts, assert_refused, refusing};
use crate::api::video_router_calls::types::VideoReply;
use crate::dispatch::video_edit::tests::{exercise, run_user_config};
use crate::operation::CallResult;

#[rstest]
#[case::empty_model(Some(""))]
#[case::model(Some("named"))]
#[case::absent(None)]
#[tokio::test]
async fn video_entry_behavior(#[case] model: Option<&str>) {
    exercise("extension", model).await;
}

#[tokio::test]
async fn user_config_runs_extension_on_the_user_router() {
    let users = Arc::new(UserPorts::default());
    let reply = run_user_config("extension", &users).await.unwrap();
    assert!(
        matches!(reply, CallResult::VideoExtension(VideoReply::Json(value)) if value == "user")
    );
    users.assert_ran("avideo_extension", "cinema");
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_extension_with_its_status(
    #[values("invalid", "build")] kind: &str,
) {
    let users = refusing(kind);
    let Err(failure) = run_user_config("extension", &users).await else {
        panic!("a refused user_config answers an error");
    };
    assert_refused(failure, kind, &users);
}

use std::future::{pending, ready};

use rstest::rstest;
use tokio_util::sync::CancellationToken;

use super::support::{entries, recorded};
use crate::api::realtime_websocket_route::session_end::{SessionLogged, release_after_session};
use crate::api::realtime_websocket_route::{
    PreCallCancelled, RejectError, Rejection, pre_call_or_cancelled, reject_session,
};

// a logged success leaves both, a logged failure leaves the slot, and nothing logged frees budget then slot
#[rstest]
#[case::success(SessionLogged { success: true, failure: false }, &[][..])]
#[case::success_and_failure(SessionLogged { success: true, failure: true }, &[][..])]
#[case::failure(SessionLogged { success: false, failure: true }, &["budget"][..])]
#[case::neither(SessionLogged { success: false, failure: false }, &["budget", "parallel"][..])]
#[tokio::test]
async fn finally_releases_what_the_logged_keys_left(
    #[case] logged: SessionLogged,
    #[case] expected: &[&str],
) {
    let (_socket, releases, journal) = recorded();
    release_after_session(&releases, logged).await.unwrap();
    assert_eq!(entries(&journal), expected);
}

// a budget release that fails stops finally before the parallel slot
#[tokio::test]
async fn a_failed_budget_release_skips_the_parallel_one_after_a_session() {
    let (_socket, mut releases, journal) = recorded();
    releases.budget_fails = true;
    let error = release_after_session(&releases, SessionLogged::default())
        .await
        .unwrap_err();
    assert_eq!(error.0, "budget");
    assert_eq!(entries(&journal), ["budget"]);
}

// a close that fails still reaches both releases, and the close error is what the rejection answers
#[tokio::test]
async fn a_failed_rejection_close_still_releases_both() {
    let (mut socket, releases, journal) = recorded();
    socket.close_fails = true;
    let error = reject_session(&mut socket, &releases, Rejection::ModelMissing)
        .await
        .unwrap_err();
    assert!(matches!(error, RejectError::Close { .. }));
    assert_eq!(
        entries(&journal)[1..],
        [String::from("budget"), String::from("parallel")]
    );
}

// the budget release comes first, and when it fails the parallel release is never reached
#[tokio::test]
async fn a_failed_rejection_budget_release_skips_the_parallel_one() {
    let (mut socket, mut releases, journal) = recorded();
    socket.close_fails = true;
    releases.budget_fails = true;
    let error = reject_session(&mut socket, &releases, Rejection::ModelMissing)
        .await
        .unwrap_err();
    assert!(matches!(error, RejectError::Budget { .. }));
    assert_eq!(entries(&journal)[1..], [String::from("budget")]);
}

// a failed parallel release after a clean close is the rejection's answer
#[tokio::test]
async fn a_failed_rejection_parallel_release_is_reported() {
    let (mut socket, mut releases, journal) = recorded();
    releases.parallel_fails = true;
    let error = reject_session(&mut socket, &releases, Rejection::ModelMissing)
        .await
        .unwrap_err();
    assert!(matches!(error, RejectError::Parallel { .. }));
    assert_eq!(
        entries(&journal)[1..],
        [String::from("budget"), String::from("parallel")]
    );
}

// a cancelled pre-call frees only the parallel slot, never the budget, and answers the cancellation
#[tokio::test]
async fn a_cancelled_pre_call_releases_only_the_parallel_slot() {
    let (_socket, releases, journal) = recorded();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = pre_call_or_cancelled(pending::<()>(), &cancellation, &releases)
        .await
        .unwrap_err();
    assert!(matches!(error, PreCallCancelled::Cancelled));
    assert_eq!(entries(&journal), ["parallel"]);
}

// a failed parallel release is what the cancelled pre-call answers
#[tokio::test]
async fn a_cancelled_pre_call_reports_a_failed_parallel_release() {
    let (_socket, mut releases, journal) = recorded();
    releases.parallel_fails = true;
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let error = pre_call_or_cancelled(pending::<()>(), &cancellation, &releases)
        .await
        .unwrap_err();
    assert!(matches!(error, PreCallCancelled::Parallel { .. }));
    assert_eq!(entries(&journal), ["parallel"]);
}

// a pre-call that finishes keeps both resources for the session
#[tokio::test]
async fn a_finished_pre_call_releases_nothing() {
    let (_socket, releases, journal) = recorded();
    let cancellation = CancellationToken::new();
    let answer = pre_call_or_cancelled(ready("data"), &cancellation, &releases)
        .await
        .unwrap();
    assert_eq!(answer, "data");
    assert!(entries(&journal).is_empty());
}

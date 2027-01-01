use std::sync::atomic::Ordering;

use betterlite_error::error::ErrorClass;

use super::support::{
    Harness, bad_gateway, chat_request, counts, deployment, json, lock, model_of, plain_class,
    settings, timeout_class,
};
use crate::call_wrapper::error::CallError;
use crate::router_completion::acompletion::RouterAsyncAttempt;
use crate::router_completion::types::{AsyncAttempt as _, AttemptScope, CallCounts, RouterError};

#[tokio::test]
async fn acompletion_error_blocked_answer_raises_content_policy() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness.routing.blocked.store(true, Ordering::SeqCst);
    let error = harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the blocked answer fails");
    let ErrorClass::ContentPolicyViolation(details) = &error.class else {
        panic!("a blocked answer raises the content policy error");
    };
    assert_eq!(details.message, "Response output was blocked.");
    assert_eq!(details.model.as_deref(), Some("group"));
    assert_eq!(details.provider.as_deref(), Some(""));
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(*lock(&harness.stamps.stamped), vec![String::from("group")]);
}

#[tokio::test]
async fn acompletion_error_timeout_appends_the_deployment_debug() {
    let mut options = settings();
    options.expose_router_debug_in_errors = true;
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("request_timeout"), json("30"));
    picked
        .litellm_params
        .insert(String::from("timeout"), json("60"));
    let harness = Harness::new(options, picked);
    lock(&harness.async_target.queue).push_back(Err(CallError::from(timeout_class("timed out"))));
    let error = harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the timeout fails");
    let ErrorClass::Timeout(details) = &error.class else {
        panic!("a timeout stays a timeout");
    };
    assert_eq!(
        details.context.message,
        "timed out\n\nDeployment Info: request_timeout: 30\ntimeout: 60"
    );
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 0,
        }
    );
    assert_eq!(*lock(&harness.stamps.stamped), vec![String::from("group")]);
}

#[tokio::test]
async fn acompletion_error_timeout_without_expose_keeps_the_message() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.async_target.queue).push_back(Err(CallError::from(timeout_class("timed out"))));
    let error = harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the timeout fails");
    let ErrorClass::Timeout(details) = &error.class else {
        panic!("a timeout stays a timeout");
    };
    assert_eq!(details.context.message, "timed out");
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 0,
        }
    );
}

#[tokio::test]
async fn acompletion_error_stamps_the_retry_count_and_failed_id() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.async_target.queue)
        .push_back(Err(CallError::from(bad_gateway("the provider is down"))));
    let error = harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the provider fails");
    assert!(matches!(error.class, ErrorClass::BadGateway(_)));
    assert_eq!(error.num_retries, Some(3));
    assert_eq!(error.failed_deployment_id.as_deref(), Some("group"));
    assert_eq!(*lock(&harness.stamps.stamped), vec![String::from("group")]);
    let stamped = lock(&harness.stamps.requests);
    assert_eq!(stamped.len(), 1);
    assert_eq!(model_of(&stamped[0]), Some("group"));
    drop(stamped);
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
}

#[tokio::test]
async fn acompletion_error_selection_failure_is_not_stamped() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let failed = RouterError::from(plain_class("no deployments are healthy"));
    *lock(&harness.routing.selection_error) = Some(failed);
    let error = harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the selection fails");
    assert!(matches!(error.class, ErrorClass::Unclassified(_)));
    assert_eq!(error.to_string(), "no deployments are healthy");
    assert_eq!(error.failed_deployment_id, None);
    assert_eq!(error.sent_body, None);
    assert!(lock(&harness.stamps.stamped).is_empty());
    assert!(lock(&harness.router.counters).is_empty());
}

// the walk reads the pick a failed selection's hook stamped, as Python's attempt shares that metadata dict with it
#[tokio::test]
async fn acompletion_error_selection_failure_keeps_the_hooks_pick() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let failed = RouterError::from(plain_class("no deployments are healthy"));
    *lock(&harness.routing.selection_error) = Some(failed);
    lock(&harness.routing.selection_pick).selection = Some(String::from("tier"));
    let attempt = RouterAsyncAttempt {
        router: harness.router.clone(),
        compaction: harness.router.parts.compaction.begin("chat"),
        scope: AttemptScope::default(),
    };
    let Err(failure) = attempt.call_for_retry(chat_request("group")).await else {
        panic!("the selection fails");
    };
    assert_eq!(failure.pre_routing.selection.as_deref(), Some("tier"));
    assert_eq!(failure.error.to_string(), "no deployments are healthy");
    assert_eq!(failure.error.failed_deployment_id, None);
}

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError,
};
use rstest::rstest;
use serde_json::Number;
use tokio::time::Instant;

use super::applied::{bare_run, budget_exceeded, install_applied};
use super::support::{
    chat_request, entry, fallbacks_adapter, lock, parts, server_error, text, two_deployments,
    with_backup,
};
use crate::completion_ports::retry_after::retry_after_seconds;
use crate::proxy_router::router::ProxyRouter;

// Wed, 21 Oct 2015 07:28:00 GMT less 30 seconds
const FIXED_NOW_SECONDS: u64 = 1_445_412_450;

fn provider_headers(retry_after: Option<&str>) -> ResponseHeaders {
    let request_id = (String::from("x-request-id"), String::from("req-7"));
    let wait = retry_after.map(|value| (String::from("Retry-After"), value.to_owned()));
    [Some(request_id), wait].into_iter().flatten().collect()
}

fn fixed_now() -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(FIXED_NOW_SECONDS))
        .unwrap()
}

#[rstest]
#[case::whole_seconds(Some("3"), Some(3))]
#[case::http_date(Some("Wed, 21 Oct 2015 07:28:00 GMT"), Some(30))]
#[case::absent(None, None)]
#[case::not_a_date(Some("soon"), None)]
fn retry_after_reads_the_provider_header(
    #[case] retry_after: Option<&str>,
    #[case] seconds: Option<i64>,
) {
    let headers = provider_headers(retry_after);
    assert_eq!(retry_after_seconds(Some(&headers), fixed_now()), seconds);
}

#[test]
fn retry_after_without_provider_headers_is_none() {
    assert_eq!(retry_after_seconds(None, fixed_now()), None);
}

// Each queued failure answers one call, and a call past them answers.
struct Scripted {
    failures: Mutex<VecDeque<RouterError>>,
    seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl AsyncAttempt for Scripted {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.seen).push(request);
        let queued = lock(&self.failures).pop_front();
        if let Some(failure) = queued {
            return Err(failure);
        }
        let body = JsonObject::from([(String::from("id"), Json::Text(String::from("answered")))]);
        Ok(AsyncAnswer::Response(Box::new(Json::Object(body))))
    }
}

struct Walked {
    answer: Result<AsyncAnswer, RouterError>,
    calls: usize,
    waited: Duration,
}

fn failed_with(headers: &ResponseHeaders) -> RouterError {
    let mut failure = RouterError::from(server_error());
    failure.response_headers = Some(Box::new(headers.clone()));
    failure
}

// one deployment, one retry, no jitter and no exponential wait, so the only wait the loop can take is the provider's
async fn solo_walk(failures: Vec<RouterError>) -> Walked {
    let entries = vec![entry("solo", "dep-a", "openai/gpt-4o")];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let attempt = Arc::new(Scripted {
        failures: Mutex::new(VecDeque::from(failures)),
        seen: Mutex::new(Vec::new()),
    });
    let handed: Arc<dyn AsyncAttempt> = Arc::<Scripted>::clone(&attempt);
    let run = FallbackRun {
        request: chat_request("solo"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    };
    let started = Instant::now();
    let answer = fallbacks_adapter(router).run(Box::new(run), handed).await;
    let waited = started.elapsed();
    let calls = lock(&attempt.seen).len();
    Walked {
        answer,
        calls,
        waited,
    }
}

#[rstest]
#[case::provider_wait(Some("2"), Duration::from_secs(2))]
#[case::no_header(None, Duration::ZERO)]
#[tokio::test(start_paused = true)]
async fn retry_after_of_a_failed_attempt_reaches_the_retry_wait(
    #[case] retry_after: Option<&str>,
    #[case] waited: Duration,
) {
    let walked = solo_walk(vec![failed_with(&provider_headers(retry_after))]).await;
    assert!(matches!(walked.answer, Ok(AsyncAnswer::Response(_))));
    assert_eq!(walked.calls, 2);
    assert_eq!(walked.waited, waited);
}

#[tokio::test]
async fn retry_after_headers_stay_on_the_error_the_walk_returns() {
    let first = request_failure("dep-a", "req-first");
    let latest = failed_with(&provider_headers(Some("0")));
    let walked = solo_walk(vec![first, latest.clone()]).await;
    assert_eq!(walked.calls, 2);
    let error = walked.answer.err().expect("every attempt failed");
    assert_eq!(error.response_headers, latest.response_headers);
    let ErrorClass::InternalServer(details) = error.class else {
        panic!("the last provider failed with a server error");
    };
    assert_eq!(details.num_retries, Some(1));
    assert_eq!(details.max_retries, Some(1));
}

fn request_failure(deployment: &str, request_id: &str) -> RouterError {
    let headers =
        ResponseHeaders::from_iter([(String::from("x-request-id"), request_id.to_owned())]);
    let mut error = failed_with(&headers);
    error.failed_deployment_id = Some(deployment.to_owned());
    error
}

fn budget_failure(deployment: &str, timeout: i64) -> RouterError {
    let mut error = RouterError::from(budget_exceeded());
    error.failed_deployment_id = Some(deployment.to_owned());
    error.timeout = Some(Box::new(Json::Number(Number::from(timeout))));
    error
}

#[rstest]
#[case::exhausted(0, 1, budget_failure("dep-a", 7))]
#[case::retry(1, 2, budget_failure("dep-b", 11))]
#[tokio::test]
async fn applied_flags_weighted_depth_preserves_attempt_timeout(
    #[case] limit: i64,
    #[case] calls: usize,
    #[case] expected: RouterError,
) {
    let router = two_deployments();
    install_applied(
        &router,
        &[("num_retries", "0"), ("enable_weighted_failover", "true")],
    );
    let mut run = bare_run();
    run.request.insert(
        String::from("max_fallbacks"),
        Json::Number(Number::from(limit)),
    );
    let failures = VecDeque::from([budget_failure("dep-a", 7), budget_failure("dep-b", 11)]);
    let attempt = Arc::new(Scripted {
        failures: Mutex::new(failures),
        seen: Mutex::new(Vec::new()),
    });
    let handed: Arc<dyn AsyncAttempt> = Arc::<Scripted>::clone(&attempt);
    let answer = fallbacks_adapter(router).run(Box::new(run), handed).await;
    assert_eq!(lock(&attempt.seen).len(), calls);
    let error = answer.err().unwrap();
    assert_eq!(error.timeout, expected.timeout);
    assert_eq!(error, expected);
}

fn backup_run() -> FallbackRun {
    let mut request = chat_request("chat");
    request.insert(
        String::from("max_fallbacks"),
        serde_json::from_str("1").unwrap(),
    );
    FallbackRun {
        request,
        fallbacks: serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap(),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    }
}

#[rstest]
#[case::primary_headers(true)]
#[case::no_primary_headers(false)]
#[tokio::test]
async fn applied_flags_identical_failures_keep_primary_details(#[case] has_headers: bool) {
    let router = with_backup();
    install_applied(
        &router,
        &[("num_retries", "0"), ("enable_weighted_failover", "true")],
    );
    let mut primary = request_failure("dep-a", "req-primary");
    if !has_headers {
        primary.response_headers = None;
    }
    primary.timeout = Some(Box::new(text("primary timeout")));
    let failures = VecDeque::from([
        primary.clone(),
        request_failure("dep-b", "req-retry"),
        request_failure("dep-c", "req-backup"),
    ]);
    let attempt = Arc::new(Scripted {
        failures: Mutex::new(failures),
        seen: Mutex::new(Vec::new()),
    });
    let handed: Arc<dyn AsyncAttempt> = Arc::<Scripted>::clone(&attempt);
    let answer = fallbacks_adapter(router)
        .run(Box::new(backup_run()), handed)
        .await;
    let seen = lock(&attempt.seen);
    let [_, retry, backup] = seen.as_slice() else {
        panic!("expected primary, weighted retry and backup");
    };
    assert_eq!(retry.get("model"), Some(&text("chat")));
    assert_eq!(backup.get("model"), Some(&text("backup")));
    let error = answer.err().unwrap();
    assert_eq!(error.response_headers, primary.response_headers);
    assert_eq!(error, primary);
}

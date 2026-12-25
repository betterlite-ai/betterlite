use std::collections::BTreeMap;
use std::iter::repeat_with;
use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{
    BudgetExceededDetails, ResponseDetails, SchemaValidationDetails, TimeoutDetails, TimeoutStatus,
};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{
    Driven, GROUP, Scenario, Step, authentication, availability, bad_request, context, drive,
    guardrail, internal, millis, mock_switch, rate_limit, stamped,
};
use crate::cooldown_decisions::failure::FailureClass;
use crate::retry_policy::policy::{RetryPolicies, RetryPolicy};
use crate::router_core::error::RoutingError;
use crate::routing_retries::attempt::ProviderFailure;
use crate::routing_retries::error::{RetryError, exhausted};
use crate::routing_timeouts::error::TimeoutError;

fn provider_error(driven: Driven) -> ErrorClass {
    match driven.retried.outcome {
        Err(RetryError::Provider(failure)) => failure.error,
        Ok(answer) => panic!("expected a provider error, got {answer}"),
        Err(other) => panic!("expected a provider error, got {other:?}"),
    }
}

fn timeout_error(driven: &Driven) -> &TimeoutError {
    match &driven.retried.outcome {
        Err(RetryError::Timeout(error)) => error,
        Ok(answer) => panic!("expected a timeout, got {answer}"),
        Err(other) => panic!("expected a timeout, got {other:?}"),
    }
}

fn policy(internal_server: Option<i64>, fallback: Option<i64>) -> RetryPolicies {
    RetryPolicies {
        global: Some(RetryPolicy {
            bad_request: None,
            authentication: None,
            timeout: None,
            rate_limit: None,
            content_policy: None,
            internal_server,
            service_unavailable: None,
            not_found: None,
            fallback,
        }),
        model_group: BTreeMap::new(),
    }
}

#[tokio::test(start_paused = true)]
async fn exhausted_retries_raise_the_latest_error_with_its_counts() {
    let scenario = Scenario::new(
        vec![
            Step::Fail("a", internal("one")),
            Step::Fail("a", internal("two")),
            Step::Fail("a", internal("three")),
        ],
        2,
    );
    let driven = drive(scenario).await;
    assert_eq!(driven.calls.len(), 3);
    assert_eq!(driven.retried.trail.attempted_retries, 2);
    assert_eq!(driven.retried.trail.backoffs, millis(&[500, 1000]));
    assert_eq!(driven.elapsed, Duration::from_millis(1500));
    assert_eq!(provider_error(driven), stamped("three", 2));
}

fn latest_deployment(driven: Driven) -> Option<String> {
    match driven.retried.outcome {
        Err(RetryError::Provider(failure)) => failure.deployment_id,
        Ok(answer) => panic!("expected a provider error, got {answer}"),
        Err(other) => panic!("expected a provider error, got {other:?}"),
    }
}

fn within(scenario: Scenario, deadline: Duration) -> Scenario {
    let mut changed = scenario;
    changed.deadline = deadline;
    changed
}

fn mocked(scenario: Scenario) -> Scenario {
    let mut changed = scenario;
    changed.request = mock_switch();
    changed
}

// LiteLLM raises the latest attempt's exception, so every way out of the loop keeps the deployment that failed last
#[rstest]
#[case::first_failure_not_retried(
    Scenario::new(vec![Step::Fail("a", authentication("key"))], 2),
    Some("a")
)]
#[case::backoff_out_of_time(
    within(
        Scenario::new(
            vec![Step::Fail("a", rate_limit("busy")), Step::Fail("b", rate_limit("busy")), Step::Answer("ok")],
            2,
        ),
        Duration::from_millis(501),
    ),
    Some("b")
)]
#[case::latest_not_retryable(
    Scenario::new(vec![Step::Fail("a", rate_limit("busy")), Step::Fail("b", bad_request("bad"))], 2),
    Some("b")
)]
#[case::retries_exhausted(
    Scenario::new(
        vec![Step::Fail("a", internal("one")), Step::Fail("b", internal("two")), Step::Fail("c", internal("three"))],
        2,
    ),
    Some("c")
)]
#[case::mock_switch_names_no_deployment(mocked(Scenario::new(Vec::new(), 0)), None)]
#[tokio::test(start_paused = true)]
async fn provider_errors_keep_the_latest_failed_deployment(
    #[case] scenario: Scenario,
    #[case] expected: Option<&str>,
) {
    let driven = drive(scenario).await;
    assert_eq!(latest_deployment(driven).as_deref(), expected);
}

fn refused(scenario: Scenario, seen: (usize, usize)) -> Scenario {
    let mut changed = scenario;
    changed.availability = vec![availability(seen.0, seen.1)];
    changed
}

fn with_request(scenario: Scenario, request: Option<i64>, policies: RetryPolicies) -> Scenario {
    let mut changed = scenario;
    changed.request_num_retries = request;
    changed.policies = policies;
    changed
}

// (provider calls, max retries the trail reports, breadcrumbs)
#[rstest]
#[case::second_error_not_retryable(
    Scenario::new(vec![Step::Fail("a", rate_limit("busy")), Step::Fail("a", bad_request("bad"))], 2),
    bad_request("bad"),
    (2, 2, 2)
)]
#[case::request_zero_disables_the_policy(
    with_request(Scenario::new(vec![Step::Fail("a", internal("down"))], 2), Some(0), policy(Some(3), None)),
    internal("down"),
    (1, 0, 0)
)]
#[case::router_zero_never_retries(Scenario::new(vec![Step::Fail("a", internal("down"))], 0), internal("down"), (1, 0, 0))]
// the fallback count applies to a guardrail block, so only the guardrail check keeps it from retrying
#[case::guardrail_block_is_never_retried(
    with_request(
        Scenario::new(vec![Step::Fail("a", guardrail("blocked")), Step::Answer("ok")], 2),
        None,
        policy(None, Some(3)),
    ),
    guardrail("blocked"),
    (1, 2, 0)
)]
#[case::no_healthy_deployment(
    refused(Scenario::new(vec![Step::Fail("a", internal("down"))], 2), (0, 1)),
    internal("down"),
    (1, 2, 0)
)]
#[case::single_deployment_auth_error(
    Scenario::new(vec![Step::Fail("a", authentication("key"))], 2),
    authentication("key"),
    (1, 2, 0)
)]
#[tokio::test(start_paused = true)]
async fn refused_errors_return_without_counts(
    #[case] scenario: Scenario,
    #[case] expected: ErrorClass,
    #[case] seen: (usize, usize, usize),
) {
    let driven = drive(scenario).await;
    assert_eq!(driven.calls.len(), seen.0);
    assert_eq!(
        driven.retried.trail.max_retries,
        i64::try_from(seen.1).unwrap()
    );
    assert_eq!(driven.retried.trail.previous_models.len(), seen.2);
    assert_eq!(provider_error(driven), expected);
}

#[rstest]
#[case::backoff_reaching_the_deadline_stops(Duration::from_millis(500), 1)]
#[case::backoff_inside_the_deadline_retries(Duration::from_millis(501), 2)]
#[tokio::test(start_paused = true)]
async fn backoff_obeys_the_routing_deadline(#[case] deadline: Duration, #[case] calls: usize) {
    let mut scenario = Scenario::new(
        vec![Step::Fail("a", rate_limit("busy")), Step::Answer("ok")],
        2,
    );
    scenario.deadline = deadline;
    let driven = drive(scenario).await;
    assert_eq!(driven.calls.len(), calls);
    if calls == 1 {
        assert!(driven.retried.trail.backoffs.is_empty());
        assert_eq!(provider_error(driven), rate_limit("busy"));
    } else {
        assert_eq!(driven.retried.outcome.unwrap(), "ok");
    }
}

#[rstest]
#[case::disconnect_while_the_attempt_fails(
    Scenario::new(vec![Step::Disconnect("a", rate_limit("busy")), Step::Answer("ok")], 2),
    TimeoutError::Cancelled,
    Duration::ZERO
)]
#[case::attempt_outlives_the_deadline(Scenario::new(vec![Step::Hang, Step::Answer("ok")], 2), TimeoutError::DeadlineExpired, Duration::from_secs(30))]
#[tokio::test(start_paused = true)]
async fn abandoned_attempts_cancel_their_transport(
    #[case] scenario: Scenario,
    #[case] expected: TimeoutError,
    #[case] elapsed: Duration,
) {
    let driven = drive(scenario).await;
    assert_eq!(driven.calls.len(), 1);
    assert_eq!(timeout_error(&driven), &expected);
    assert_eq!(driven.elapsed, elapsed);
    assert!(driven.attempt_tokens[0].is_cancelled());
}

#[rstest]
#[case::during_the_backoff(Step::Fail("a", rate_limit("busy")))]
#[case::during_the_attempt(Step::Hang)]
#[tokio::test(start_paused = true)]
async fn disconnect_stops_at_once(#[case] first: Step) {
    let mut scenario = Scenario::new(vec![first, Step::Answer("ok")], 2);
    scenario.cancel_after = Some(Duration::from_millis(100));
    let driven = drive(scenario).await;
    assert_eq!(driven.calls.len(), 1);
    assert_eq!(timeout_error(&driven), &TimeoutError::Cancelled);
    assert_eq!(driven.elapsed, Duration::from_millis(100));
    assert!(driven.attempt_tokens[0].is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn unroutable_attempt_is_not_retried() {
    let driven = drive(Scenario::new(vec![Step::Unroutable, Step::Answer("ok")], 2)).await;
    assert_eq!(driven.calls.len(), 1);
    let Err(RetryError::Routing(error)) = &driven.retried.outcome else {
        panic!(
            "expected the routing error, got {:?}",
            driven.retried.outcome
        );
    };
    assert!(matches!(**error, RoutingError::Cancelled));
}

#[tokio::test(start_paused = true)]
async fn non_retryable_answers_skip_their_deployment() {
    let mut scenario = Scenario::new(
        vec![
            Step::Fail("a", authentication("key")),
            Step::Fail("b", authentication("key")),
            Step::Fail("a", internal("down")),
            Step::Answer("ok"),
        ],
        3,
    );
    scenario.availability = vec![availability(1, 2)];
    let driven = drive(scenario).await;
    let skipped: Vec<_> = driven
        .calls
        .iter()
        .map(|call| call.skipped.clone())
        .collect();
    let both = vec!["a".to_owned(), "b".to_owned()];
    assert_eq!(
        skipped,
        vec![vec![], vec!["a".to_owned()], both.clone(), both]
    );
}

#[tokio::test(start_paused = true)]
async fn breadcrumbs_keep_the_latest_four() {
    let steps = repeat_with(|| Step::Fail("a", internal("down")))
        .take(5)
        .collect();
    let driven = drive(Scenario::new(steps, 4)).await;
    let trail = &driven.retried.trail;
    let attempts: Vec<_> = trail
        .previous_models
        .iter()
        .map(|attempt| attempt.attempted_retries)
        .collect();
    assert_eq!(attempts, vec![1, 2, 3, 4]);
    assert_eq!(trail.request_retry_count, 5);
    assert_eq!(driven.calls.len(), 5);
}

#[tokio::test(start_paused = true)]
async fn plain_exception_has_no_status() {
    let plain = ErrorClass::Unclassified(Box::new(context("boom")));
    let driven = drive(Scenario::new(
        vec![Step::Fail("a", plain), Step::Answer("ok")],
        1,
    ))
    .await;
    let attempt = &driven.retried.trail.previous_models[0];
    assert_eq!(attempt.class, FailureClass::Unclassified);
    assert_eq!(attempt.status, None);
    assert!(driven.calls[1].skipped.is_empty());
}

fn timeout() -> ErrorClass {
    ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: context("slow"),
        original_status: TimeoutStatus(408),
    }))
}

fn budget() -> ErrorClass {
    ErrorClass::BudgetExceeded(Box::new(BudgetExceededDetails {
        current_cost: Decimal::ONE,
        max_budget: Decimal::ONE,
        message: None,
        provider: String::new(),
        entity_type: None,
        entity_id: None,
        status_code: 400,
    }))
}

fn schema_error() -> ErrorClass {
    ErrorClass::JsonSchemaValidation(Box::new(SchemaValidationDetails {
        model: GROUP.to_owned(),
        provider: "openai".to_owned(),
        raw_response: "{}".to_owned(),
        schema: "{}".to_owned(),
    }))
}

fn counted_bad_request() -> ErrorClass {
    let mut details = ResponseDetails::with_status(context("bad"), Some(400));
    details.max_retries = Some(3);
    details.num_retries = Some(3);
    ErrorClass::BadRequest(Box::new(details))
}

fn counted_timeout() -> ErrorClass {
    let mut counted = context("slow");
    counted.max_retries = Some(3);
    counted.num_retries = Some(3);
    ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: counted,
        original_status: TimeoutStatus(408),
    }))
}

#[rstest]
#[case::response_family(bad_request("bad"), counted_bad_request())]
#[case::context_family(internal("x"), stamped("x", 3))]
#[case::nested_context(timeout(), counted_timeout())]
#[case::budget_is_no_litellm_exception_type(budget(), budget())]
#[case::guardrail_is_no_litellm_exception_type(guardrail("g"), guardrail("g"))]
#[case::json_schema_validation_keeps_no_counters(schema_error(), schema_error())]
fn exhaustion_stamps_only_litellm_exception_types(
    #[case] error: ErrorClass,
    #[case] expected: ErrorClass,
) {
    let failure = ProviderFailure {
        error,
        deployment_id: Some(String::from("a")),
        deployment_num_retries: None,
        retry_after: None,
    };
    let RetryError::Provider(stamped_error) = exhausted(failure, 3) else {
        panic!("exhaustion answers the provider error");
    };
    assert_eq!(stamped_error.error, expected);
    assert_eq!(stamped_error.deployment_id.as_deref(), Some("a"));
}

#[tokio::test(start_paused = true)]
async fn refused_error_carries_the_deployment_count() {
    let mut scenario = Scenario::new(vec![Step::Fail("a", internal("down"))], 2);
    scenario.request_num_retries = Some(0);
    scenario.deployment_num_retries = Some(1);
    let mut counted = context("down");
    counted.num_retries = Some(1);
    let driven = drive(scenario).await;
    assert_eq!(driven.calls.len(), 1);
    assert_eq!(
        provider_error(driven),
        ErrorClass::InternalServer(Box::new(counted))
    );
}

#[tokio::test(start_paused = true)]
async fn mock_rate_limit_raises_before_any_provider_call() {
    let mut scenario = Scenario::new(Vec::new(), 2);
    scenario.request_num_retries = Some(0);
    scenario.deployment_num_retries = Some(1);
    scenario.request = mock_switch();
    let driven = drive(scenario).await;
    assert!(driven.calls.is_empty());
    let ErrorClass::RateLimit(details) = provider_error(driven) else {
        panic!("the switch raises a rate limit error");
    };
    assert_eq!(details.context.num_retries, Some(1));
    assert_eq!(details.context.max_retries, None);
    assert_eq!(details.context.model.as_deref(), Some(GROUP));
}

#[tokio::test(start_paused = true)]
async fn mock_rate_limit_is_logged_without_a_deployment() {
    let mut scenario = Scenario::new(vec![Step::Answer("ok")], 0);
    scenario.deployment_num_retries = Some(1);
    scenario.request = mock_switch();
    let driven = drive(scenario).await;
    assert_eq!(driven.retried.outcome.unwrap(), "ok");
    let call = &driven.calls[0];
    assert_eq!(
        (call.attempted_retries, call.max_retries, call.breadcrumbs),
        (1, 1, 1)
    );
    assert!(call.skipped.is_empty());
    let attempt = &driven.retried.trail.previous_models[0];
    assert_eq!(attempt.deployment_id, None);
    assert_eq!(attempt.class, FailureClass::RateLimit);
}

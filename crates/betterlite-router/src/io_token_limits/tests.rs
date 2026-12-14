#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_core::api::responses_usage::{UsageInput, normalize_usage};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::usage_sum::PromptTokensDetails;
use betterlite_prompts::arguments::json::Object;
use betterlite_tokenizer::reservation::RequestBody;
use rstest::rstest;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{Attempt, Outcome, settle};
use crate::context::{self, RouteStage};
use crate::io_token_reservations::counter::{CountObservation, IoCounter};
use crate::io_token_reservations::error::{IoChannel, IoPreCallError, RateLimitExceeded};
use crate::io_token_reservations::estimate::{InputTokenCounter, IoInputField};
use crate::io_token_reservations::reservation::{
    IoReservation, read_reservation, stash_reservation,
};
use crate::io_token_reservations::service::IoTokenReservations;
use crate::io_token_reservations::usage::{UsageTokens, resolve_reconcile_usage};
use crate::model_rate_limits::error::ModelRateLimitError;
use crate::model_rate_limits::service::SuccessUsage;
use crate::model_rate_limits::tests::support::{FakeCache, service, spec, tpm_key, with_param};
use crate::router_core::candidates::CandidateSet;
use crate::router_core::tests::support::{NoLimits, Providers, route_context, route_request};
use crate::routing_retries::attempt::AttemptRequest;
use crate::routing_retries::trail::RetryTrail;
use crate::static_eligibility::request::RequestFacts;

#[derive(Default)]
struct Counts(Mutex<Vec<i64>>);

#[async_trait]
impl IoCounter for Counts {
    async fn increment_counter(&self, key: &str, value: i64, ttl: u64) -> CountObservation {
        assert_eq!(ttl, 60);
        self.0.lock().unwrap().push(value);
        if key == "lost" {
            return CountObservation::Unavailable;
        }
        CountObservation::Counted(value)
    }
}

#[async_trait]
impl InputTokenCounter for Counts {
    async fn count_field(&self, _: &str, _: IoInputField, _: &Json) -> Option<usize> {
        Some(4)
    }
}

fn success(prompt_tokens: i64, completion_tokens: i64, cached_tokens: i64) -> Outcome {
    Outcome::Success(resolve_reconcile_usage(
        Some(UsageTokens {
            prompt_tokens,
            completion_tokens,
            cached_tokens,
        }),
        None,
    ))
}

#[rstest]
#[case::cache_read(success(9,1,3), vec![2,-4])]
#[case::over_cached(success(4,8,7), vec![-4,3])]
#[case::exact(success(4,5,0), vec![])]
#[case::missing(Outcome::Success(resolve_reconcile_usage(None,None)), vec![])]
#[case::explicit_zero(success(0,0,0), vec![-4,-5])]
#[case::refund(Outcome::Failure, vec![-4,-5])]
#[tokio::test]
async fn io_token_limits_behaviors(#[case] outcome: Outcome, #[case] expected: Vec<i64>) {
    let counts = Counts::default();
    let mut body = RequestBody::new();
    let mut reservation = IoReservation {
        itpm_reserved: 4,
        otpm_reserved: 5,
        itpm_key: Some("lost".to_owned()),
        otpm_key: Some("out".to_owned()),
    };
    stash_reservation(&mut body, &reservation);
    settle(&counts, &mut body, outcome).await;
    assert_eq!(read_reservation(&body), None);
    settle(&counts, &mut body, Outcome::Failure).await;
    assert_eq!(*counts.0.lock().unwrap(), expected);
    reservation.otpm_key = None;
    stash_reservation(&mut body, &reservation);
    settle(&counts, &mut body, Outcome::Failure).await;
    assert_eq!(read_reservation(&body), None);
}

fn attempt(counts: &Arc<Counts>, cache: Arc<FakeCache>) -> Attempt {
    let counter = Arc::clone(counts);
    let estimator = Arc::clone(counts);
    let reservations = IoTokenReservations {
        counter,
        estimator,
        catalog: Arc::new(ModelCatalog::default()),
        clock: Arc::new(|| UNIX_EPOCH),
    };
    Attempt::bind(Arc::new(reservations), TaskTracker::new(), |hook| {
        Some(service(cache, Some(hook)))
    })
    .unwrap()
}

fn retry(trail: &RetryTrail) -> AttemptRequest<'_> {
    AttemptRequest {
        trail,
        deadline: Instant::now(),
        skipped_deployment_ids: &[],
        cancellation: CancellationToken::new(),
    }
}

#[rstest]
#[case::exact(4, true)]
#[case::below(5, true)]
#[case::above(3, false)]
#[tokio::test]
async fn io_token_limits_boundaries(#[case] limit: i64, #[case] accepted: bool) {
    let counts = Arc::new(Counts::default());
    let owner = attempt(&counts, Arc::new(FakeCache::new()));
    let facts = RequestFacts::default();
    let request = route_request("group", &facts);
    let mut route = route_context(&request, &owner, &NoLimits, &Providers::Unknown);
    let kwargs: Object = serde_json::from_str(r#"{"max_tokens":2}"#).unwrap();
    let messages: Vec<_> = serde_json::from_str(r#"[{"role":"user","content":"one"}]"#).unwrap();
    route.policy.prompt.messages = Some(&messages);
    route.policy.prompt.request_kwargs = Some(&kwargs);
    let input = with_param(spec("group", "a", "model"), "itpm", limit);
    let selected = with_param(input, "otpm", 2);
    let pool = CandidateSet {
        deployments: vec![selected.clone()],
    };
    let kept = context::run(RouteStage::ModelRateLimits, pool, &route)
        .await
        .unwrap();
    if accepted {
        assert_eq!(kept.deployments, [selected]);
        let trail = RetryTrail::default();
        let cancelled = retry(&trail);
        cancelled.cancellation.cancel();
        owner.run(&cancelled, async { Ok(()) }).await.unwrap_err();
        assert_eq!(*counts.0.lock().unwrap(), [4, 2, -4, -2]);
    } else {
        assert!(kept.deployments.is_empty());
        let mut body = serde_json::from_str(r#"{"prompt":"one"}"#).unwrap();
        let result = owner.check.async_pre_call_check(&selected, &mut body).await;
        let ModelRateLimitError::IoToken(IoPreCallError::RateLimit(fields)) = result.unwrap_err()
        else {
            panic!("unexpected error")
        };
        assert_eq!(fields.channel, IoChannel::Itpm);
        assert_eq!((fields.limit, fields.current), (3, 4));
        assert_eq!(RateLimitExceeded::STATUS_CODE, 429);
        assert_eq!(RateLimitExceeded::CODE, "429");
        assert_eq!(RateLimitExceeded::ERROR_TYPE, "throttling_error");
        assert_eq!(*counts.0.lock().unwrap(), [4, -4, 4, -4]);
    }
}

#[tokio::test]
async fn stale_then_success() {
    let counts = Arc::new(Counts::default());
    let cache = Arc::new(FakeCache::new());
    let owner = attempt(&counts, Arc::clone(&cache));
    let selected = with_param(spec("group", "a", "model"), "itpm", 1);
    let mut body = RequestBody::new();
    let check = &owner.check;
    let first = check.async_pre_call_check(&selected, &mut body).await;
    first.unwrap();
    let trail = RetryTrail::default();
    let request = retry(&trail);
    let send = async {
        check
            .async_pre_call_check(&selected, &mut body)
            .await
            .unwrap();
        Ok(())
    };
    owner.run(&request, send).await.unwrap();
    let model = SuccessUsage {
        model_id: Some("a"),
        model: Some("model"),
        total_tokens: 10,
    };
    let mut used = normalize_usage(UsageInput::Absent).unwrap();
    used.prompt_tokens = 7;
    used.prompt_tokens_details = Some(PromptTokensDetails {
        cached_tokens: Some(2),
        ..PromptTokensDetails::default()
    });
    owner.success(Some(&used), None, &model).await;
    assert_eq!(*counts.0.lock().unwrap(), [1, -1, 1, 4]);
    assert_eq!(cache.local_value(&tpm_key("model")), Some(10));
}

#[tokio::test]
async fn rollback_and_drop() {
    let counts = Arc::new(Counts::default());
    let owner = attempt(&counts, Arc::new(FakeCache::new()));
    let deployment = with_param(spec("group", "a", "model"), "itpm", 1);
    let refused = with_param(deployment.clone(), "rpm", 0);
    let mut body = RequestBody::new();
    let check = &owner.check;
    let blocked = check.async_pre_call_check(&refused, &mut body).await;
    blocked.unwrap_err();
    assert_eq!(*counts.0.lock().unwrap(), [1, -1]);
    let accepted = check.async_pre_call_check(&deployment, &mut body).await;
    accepted.unwrap();
    drop(owner);
    assert_eq!(*counts.0.lock().unwrap(), [1, -1, 1, -1]);
}

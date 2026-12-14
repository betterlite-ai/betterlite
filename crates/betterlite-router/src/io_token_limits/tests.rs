#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_core::api::responses_usage::{UsageInput, normalize_usage};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use betterlite_tokenizer::reservation::RequestBody;
use rstest::rstest;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{Attempt, FinalUsage, Outcome, settle};
use crate::context::RouteStage;
use crate::io_token_reservations::counter::{CountObservation, IoCounter};
use crate::io_token_reservations::error::{IoChannel, IoPreCallError, RateLimitExceeded};
use crate::io_token_reservations::estimate::{InputTokenCounter, IoInputField};
use crate::io_token_reservations::reservation::{
    IoReservation, read_reservation, stash_reservation,
};
use crate::io_token_reservations::service::IoTokenReservations;
use crate::io_token_reservations::usage::{UsageTokens, resolve_reconcile_usage};
use crate::model_rate_limits::error::ModelRateLimitError;
use crate::model_rate_limits::tests::support::{FakeCache, service, spec, tpm_key, with_param};
use crate::router_core::route::stage_single;
use crate::router_core::tests::support::{NoLimits, Providers, route_context, route_request};
use crate::routing_retries::attempt::AttemptRequest;
use crate::routing_retries::trail::RetryTrail;
use crate::static_eligibility::request::RequestFacts;

#[derive(Default)]
struct Counts(Mutex<Vec<i64>>);

#[async_trait]
impl IoCounter for Counts {
    async fn increment_counter(&self, key: &str, value: i64, ttl_seconds: u64) -> CountObservation {
        assert_eq!(ttl_seconds, 60);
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

fn success(raw: &str) -> Outcome {
    let usage = serde_json::from_str(raw).unwrap();
    let reported = UsageTokens::from_usage(&usage);
    Outcome::Success(resolve_reconcile_usage(reported, None))
}

#[rstest]
#[case::cache_read(success(r#"{"prompt_tokens":9,"completion_tokens":1,"cache_read_input_tokens":3}"#), vec![2,-4])]
#[case::over_cached(success(r#"{"prompt_tokens":4,"completion_tokens":8,"cache_read_input_tokens":7}"#), vec![-4,3])]
#[case::exact(success(r#"{"prompt_tokens":4,"completion_tokens":5}"#), vec![])]
#[case::missing(success("{}"), vec![])]
#[case::explicit_zero(success(r#"{"prompt_tokens":0,"completion_tokens":0}"#), vec![-4,-5])]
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
    counts.0.lock().unwrap().clear();
    reservation.otpm_key = None;
    stash_reservation(&mut body, &reservation);
    settle(&counts, &mut body, Outcome::Failure).await;
    assert_eq!(read_reservation(&body), None);
    assert_eq!(*counts.0.lock().unwrap(), [-4]);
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
#[case::exact(4, true, r#"{"max_tokens":2}"#)]
#[case::below(5, true, r#"{"max_tokens":2}"#)]
#[case::above(3, false, r#"{"max_tokens":2}"#)]
#[case::prompt(4, true, r#"{"prompt":"one","max_completion_tokens":2}"#)]
#[case::input(4, true, r#"{"input":"one","max_output_tokens":2}"#)]
#[case::chat(4, true, r#"{"messages":[],"max_tokens":2}"#)]
#[tokio::test]
async fn io_token_limits_boundaries(#[case] limit: i64, #[case] accepted: bool, #[case] raw: &str) {
    let counts = Arc::new(Counts::default());
    let owner = attempt(&counts, Arc::new(FakeCache::new()));
    let facts = RequestFacts::default();
    let request = route_request("group", &facts);
    let mut route = route_context(&request, &owner, &NoLimits, &Providers::Unknown);
    let kwargs: Object = serde_json::from_str(raw).unwrap();
    let messages: Vec<_> = serde_json::from_str(r#"[{"role":"user","content":"one"}]"#).unwrap();
    route.policy.prompt.messages = (kwargs.len() == 1).then_some(&messages);
    route.policy.prompt.request_kwargs = Some(&kwargs);
    let input = with_param(spec("group", "a", "model"), "itpm", limit);
    let selected = with_param(input, "otpm", 2);
    let pick = stage_single(&route, RouteStage::ModelRateLimits, selected.clone()).await;
    let kept = pick.unwrap();
    if accepted {
        assert_eq!(kept, Some(selected));
        let trail = RetryTrail::default();
        let cancelled = retry(&trail);
        cancelled.cancellation.cancel();
        owner.run(&cancelled, async { Ok(()) }).await.unwrap_err();
        assert_eq!(*counts.0.lock().unwrap(), [4, 2, -4, -2]);
    } else {
        assert_eq!(kept, None);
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

#[rstest]
#[case::cached(r#"{"prompt_tokens":7,"prompt_tokens_details":{"cached_tokens":2},"total_tokens":10}"#, None, vec![1,-1,1,4])]
#[case::responses(r#"{"input_tokens":7,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}}"#, None, vec![1,-1,1,6])]
#[case::total_only(r#"{"total_tokens":22}"#, None, vec![1,-1,1])]
#[case::missing("{}", None, vec![1,-1,1])]
#[case::zero(r#"{"prompt_tokens":0,"completion_tokens":0}"#, None, vec![1,-1,1,-1])]
#[case::logged(r#"{"total_tokens":22}"#, Some(UsageTokens{prompt_tokens:5,completion_tokens:0,cached_tokens:0}), vec![1,-1,1,4])]
#[tokio::test]
async fn stale_then_success(
    #[case] raw: &str,
    #[case] logged: Option<UsageTokens>,
    #[case] expected: Vec<i64>,
) {
    let counts = Arc::new(Counts::default());
    let cache = Arc::new(FakeCache::new());
    let owner = attempt(&counts, Arc::clone(&cache));
    let pick = with_param(spec("group", "a", "model"), "itpm", 1);
    let mut body = RequestBody::new();
    let check = &owner.check;
    check.async_pre_call_check(&pick, &mut body).await.unwrap();
    let trail = RetryTrail::default();
    let send = async {
        assert_eq!(*counts.0.lock().unwrap(), [1, -1]);
        Ok(())
    };
    owner.run(&retry(&trail), send).await.unwrap();
    check.async_pre_call_check(&pick, &mut body).await.unwrap();
    let reported = serde_json::from_str(raw).unwrap();
    let mapping = serde_json::to_value(&reported).unwrap();
    let used = normalize_usage(UsageInput::Mapping(&mapping)).unwrap();
    let usage = FinalUsage {
        normalized: &used,
        reported: Some(&reported),
        logged,
    };
    owner.success(&usage, Some("a"), Some("model")).await;
    assert_eq!(*counts.0.lock().unwrap(), expected);
    let total = used.total_tokens;
    let charged = cache.local_value(&tpm_key("model"));
    assert_eq!(charged, (total != 0).then_some(total));
}

#[tokio::test]
async fn rollback_and_drop() {
    let counts = Arc::new(Counts::default());
    let owner = attempt(&counts, Arc::new(FakeCache::new()));
    let pick = with_param(spec("group", "a", "model"), "itpm", 1);
    let refused = with_param(pick.clone(), "rpm", 0);
    let forged = r#"{"metadata":{"_litellm_itpm_reserved":8,"_litellm_itpm_cache_key":"other"}}"#;
    let mut body = serde_json::from_str(forged).unwrap();
    let check = &owner.check;
    let blocked = check.async_pre_call_check(&refused, &mut body).await;
    blocked.unwrap_err();
    assert_eq!(read_reservation(&body), None);
    assert_eq!(*counts.0.lock().unwrap(), [1, -1]);
    check.async_pre_call_check(&pick, &mut body).await.unwrap();
    drop(owner);
    assert_eq!(*counts.0.lock().unwrap(), [1, -1, 1, -1]);
}

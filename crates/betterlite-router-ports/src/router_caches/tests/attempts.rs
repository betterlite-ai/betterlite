use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::error::details::{RateLimitDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::keys::{UsageKeys, usage_keys};
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use chrono::{DateTime, FixedOffset};
use rstest::rstest;

use super::support::{CONFIG, caches, load, router};
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::attempts::{AttemptLeg, DeploymentCallbacks};
use crate::router_caches::reads::CooldownReads;
use crate::router_source::{NoRouter, RouterSource};

const GROUP: &str = r#"{"model_group":"g","deployment":"original"}"#;
const FIRST: &str = "dep-1";
const SECOND: &str = "dep-2";
const BODY: &str = r#"{"id":"chat-one","usage":{"total_tokens":17}}"#;

struct Missing;

impl RouterSource for Missing {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        Err(NoRouter)
    }
}

struct Fixed;

impl WrapperClock for Fixed {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-03-03T08:13:10+02:00").unwrap()
    }

    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

fn keys(id: &str) -> UsageKeys {
    usage_keys(id, "original", Fixed.now().to_utc())
}

fn limited() -> CallError {
    let details = RateLimitDetails {
        context: ErrorContext {
            message: "provider busy".to_owned(),
            model: Some("gpt-4o".to_owned()),
            provider: Some("openai".to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        },
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    };
    let mut error = CallError::from(ErrorClass::RateLimit(Box::new(details)));
    error.num_retries = Some(2);
    error
}

struct Provider {
    answer: CallOutcome,
    failure: CallError,
    name: &'static str,
}

#[async_trait]
impl CallTarget for Provider {
    fn name(&self) -> &str {
        self.name
    }

    async fn call(
        &self,
        request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        assert_eq!(request.get("model"), Some(&Json::Text("chat".to_owned())));
        if model_info_id(&request) == Some(FIRST) || request.contains_key("fail") {
            return Err(self.failure.clone());
        }
        Ok(self.answer.clone())
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        assert!(request.contains_key("retry"));
        self.call(request, logging).await
    }
}

fn request(id: &str) -> RequestMap {
    let mut params = RequestMap::new();
    params.insert("model".to_owned(), Json::Text("chat".to_owned()));
    params.insert("metadata".to_owned(), serde_json::from_str(GROUP).unwrap());
    let info = RequestMap::from([("id".to_owned(), Json::Text(id.to_owned()))]);
    params.insert("model_info".to_owned(), Json::Object(info));
    params
}

fn target(leg: AttemptLeg) -> DeploymentCallbacks {
    let loaded = load(&CONFIG.replace("gpt-4o-mini}", "gpt-4o-mini, tpm: 1200}"));
    let built = caches(&loaded);
    DeploymentCallbacks {
        source: Arc::new(router(&loaded)),
        counters: built.counters,
        cooldowns: built.cooldowns,
        leg,
        clock: Arc::new(Fixed),
        inner: Arc::new(Provider {
            answer: CallOutcome::Response(serde_json::from_str(BODY).unwrap()),
            failure: limited(),
            name: "acompletion",
        }),
    }
}

async fn cooling(target: &DeploymentCallbacks) -> Vec<String> {
    let reads = CooldownReads {
        service: Arc::clone(&target.cooldowns),
    };
    reads.cooling(&[FIRST.to_owned(), SECOND.to_owned()]).await
}

#[tokio::test]
async fn attempts_async_failure_cools_and_counts_before_returning_the_error() {
    let callbacks = target(AttemptLeg::Async);
    assert_eq!(callbacks.name(), "acompletion");
    assert_eq!(callbacks.call(request(FIRST), None).await, Err(limited()));
    assert_eq!(cooling(&callbacks).await, [FIRST]);
    assert_eq!(callbacks.counters.failures_for_minute(FIRST), 1);
    assert_eq!(callbacks.counters.successes_for_minute(FIRST), 0);
    assert_eq!(callbacks.counters.read(&keys(FIRST).rpm), Some(1));
    assert_eq!(callbacks.counters.read(&keys(FIRST).tpm), None);
}

#[tokio::test]
async fn attempts_sync_failure_cools_without_rpm() {
    let callbacks = target(AttemptLeg::Sync);
    assert_eq!(callbacks.call(request(FIRST), None).await, Err(limited()));
    assert_eq!(cooling(&callbacks).await, [FIRST]);
    assert_eq!(callbacks.counters.failures_for_minute(FIRST), 1);
    assert_eq!(callbacks.counters.read(&keys(FIRST).rpm), None);
    assert_eq!(callbacks.counters.read(&keys(FIRST).tpm), None);
}

#[tokio::test]
async fn attempts_retry_respects_provider_delay() {
    let mut callbacks = target(AttemptLeg::Async);
    let mut failure = limited();
    let headers = [("Retry-After".to_owned(), "12".to_owned())];
    failure.response_headers = Some(Box::new(headers.into_iter().collect()));
    callbacks.inner = Arc::new(Provider {
        answer: CallOutcome::Response(Json::Null),
        failure: failure.clone(),
        name: "acompletion",
    });
    let mut params = request(FIRST);
    params.insert("retry".to_owned(), Json::Bool(true));
    assert_eq!(callbacks.retry(params, None).await, Err(failure));
    assert_eq!(callbacks.counters.failures_for_minute(FIRST), 1);
    let reads = CooldownReads {
        service: callbacks.cooldowns,
    };
    assert_eq!(
        reads.min_cooldown(&[FIRST.to_owned()]).to_bits(),
        12.0_f64.to_bits()
    );
}

#[tokio::test]
async fn attempts_without_a_stamp_ignore_caller_metadata() {
    let callbacks = target(AttemptLeg::Async);
    let mut params = request(FIRST);
    params.shift_remove("model_info");
    let Json::Object(metadata) = params.get_mut("metadata").unwrap() else {
        panic!("metadata");
    };
    metadata.insert(
        "model_info".to_owned(),
        serde_json::from_str(r#"{"id":"dep-1"}"#).unwrap(),
    );
    params.insert("fail".to_owned(), Json::Bool(true));
    assert_eq!(callbacks.call(params, None).await, Err(limited()));
    assert!(cooling(&callbacks).await.is_empty());
    assert_eq!(callbacks.counters.failures_for_minute(FIRST), 0);
    assert_eq!(callbacks.counters.read(&keys(FIRST).rpm), None);
}

#[tokio::test]
async fn attempts_without_router_skip_both_callbacks() {
    let mut callbacks = target(AttemptLeg::Async);
    callbacks.source = Arc::new(Missing);
    assert_eq!(callbacks.call(request(FIRST), None).await, Err(limited()));
    callbacks.call(request(SECOND), None).await.unwrap();
    assert!(cooling(&callbacks).await.is_empty());
    assert_eq!(callbacks.counters.failures_for_minute(FIRST), 0);
    assert_eq!(callbacks.counters.successes_for_minute(SECOND), 0);
    assert_eq!(callbacks.counters.read(&keys(FIRST).rpm), None);
    assert_eq!(callbacks.counters.read(&keys(SECOND).rpm), None);
}

#[tokio::test]
async fn attempts_sync_success_counts_only_the_minute() {
    let callbacks = target(AttemptLeg::Sync);
    let answer = callbacks.call(request(SECOND), None).await.unwrap();
    assert_eq!(
        answer,
        CallOutcome::Response(serde_json::from_str(BODY).unwrap())
    );
    assert_eq!(callbacks.counters.successes_for_minute(SECOND), 1);
    assert_eq!(callbacks.counters.read(&keys(SECOND).rpm), None);
    assert_eq!(callbacks.counters.read(&keys(SECOND).tpm), None);
}

#[tokio::test]
async fn attempts_sync_success_needs_a_group_and_a_stamp() {
    let callbacks = target(AttemptLeg::Sync);
    let mut params = request(SECOND);
    params.shift_remove("metadata");
    callbacks.call(params, None).await.unwrap();
    let mut unstamped = request(SECOND);
    unstamped.shift_remove("model_info");
    callbacks.call(unstamped, None).await.unwrap();
    assert_eq!(callbacks.counters.successes_for_minute(SECOND), 0);
}

#[tokio::test]
async fn attempts_async_success_needs_a_live_deployment() {
    let callbacks = target(AttemptLeg::Async);
    callbacks.call(request("gone"), None).await.unwrap();
    assert_eq!(callbacks.counters.successes_for_minute("gone"), 0);
    assert_eq!(callbacks.counters.read(&keys("gone").rpm), None);
}

#[tokio::test]
async fn attempts_credit_only_uncounted_tokens() {
    let callbacks = target(AttemptLeg::Async);
    let mut params = request(SECOND);
    let counted = r#"{"_litellm_router_usage_counted_tokens":7}"#;
    params.insert(
        "litellm_metadata".to_owned(),
        serde_json::from_str(counted).unwrap(),
    );
    callbacks.call(params, None).await.unwrap();
    assert_eq!(callbacks.counters.successes_for_minute(SECOND), 1);
    assert_eq!(callbacks.counters.read(&keys(SECOND).tpm), Some(10));
    assert_eq!(
        callbacks
            .counters
            .read(&keys(SECOND).rpm)
            .unwrap_or_default(),
        0
    );
}

fn chat() -> CallOutcome {
    let chunks =
        r#"[{"usage":null},{"usage":{"total_tokens":11}},{"usage":{"total_tokens":17}},{}]"#;
    CallOutcome::ChatStream(ChatStream {
        model_response: serde_json::from_str(chunks).unwrap(),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: AdditionalHeaders::new(),
    })
}

#[rstest]
#[case::ordinary(CallOutcome::Response(serde_json::from_str(BODY).unwrap()),17)]
#[case::chat(chat(), 17)]
#[case::responses(CallOutcome::ResponsesStream(serde_json::from_str(
    r#"[{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":7,"total_tokens":17}}}]"#
).unwrap()),17)]
#[case::missing(CallOutcome::Response(Json::Null), 0)]
#[case::malformed(CallOutcome::Response(serde_json::from_str(r#"{"usage":{"total_tokens":"oops"}}"#).unwrap()),0)]
#[tokio::test]
async fn attempts_async_success_counts_the_answer_once(
    #[case] answer: CallOutcome,
    #[case] total: i64,
) {
    let mut callbacks = target(AttemptLeg::Async);
    callbacks.inner = Arc::new(Provider {
        answer: answer.clone(),
        failure: limited(),
        name: "acompletion",
    });
    assert_eq!(callbacks.call(request(SECOND), None).await, Ok(answer));
    assert_eq!(callbacks.counters.successes_for_minute(SECOND), 1);
    assert_eq!(callbacks.counters.failures_for_minute(SECOND), 0);
    assert_eq!(
        callbacks
            .counters
            .read(&keys(SECOND).tpm)
            .unwrap_or_default(),
        total
    );
    assert_eq!(callbacks.counters.read(&keys(SECOND).rpm), Some(1));
}

#[rstest]
#[case::sync_batch(AttemptLeg::Sync, "retrieve_batch")]
#[case::sync_async_batch(AttemptLeg::Sync, "aretrieve_batch")]
#[case::async_batch(AttemptLeg::Async, "aretrieve_batch")]
#[case::websocket(AttemptLeg::Async, "_aresponses_websocket")]
#[case::realtime(AttemptLeg::Async, "_arealtime")]
#[tokio::test]
async fn attempts_exclude_session_and_batch_successes(
    #[case] leg: AttemptLeg,
    #[case] name: &'static str,
) {
    let mut callbacks = target(leg);
    callbacks.inner = Arc::new(Provider {
        answer: CallOutcome::Response(serde_json::from_str(BODY).unwrap()),
        failure: limited(),
        name,
    });
    callbacks.call(request(SECOND), None).await.unwrap();
    assert_eq!(callbacks.counters.successes_for_minute(SECOND), 0);
    assert_eq!(callbacks.counters.read(&keys(SECOND).rpm), None);
    assert_eq!(callbacks.counters.read(&keys(SECOND).tpm), None);
}

#[tokio::test]
async fn attempts_cost_poll_skips_cooldown_but_still_counts_rpm() {
    let mut callbacks = target(AttemptLeg::Async);
    let details = ResponseDetails::for_provider("poll".to_owned(), None, "openai");
    let failure = CallError::from(ErrorClass::NotFound(Box::new(details)));
    callbacks.inner = Arc::new(Provider {
        answer: CallOutcome::Response(Json::Null),
        failure: failure.clone(),
        name: "acompletion",
    });
    let mut params = request(FIRST);
    let origin = r#"{"internal_call_origin":"background_response_cost_poll"}"#;
    params.insert(
        "litellm_metadata".to_owned(),
        serde_json::from_str(origin).unwrap(),
    );
    assert_eq!(callbacks.call(params, None).await, Err(failure));
    assert_eq!(callbacks.counters.failures_for_minute(FIRST), 0);
    assert_eq!(callbacks.counters.read(&keys(FIRST).rpm), Some(1));
    assert!(cooling(&callbacks).await.is_empty());
}

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::request_scheduler::Settings as SchedulerSettings;
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::request_scheduler::error::SchedulerError;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_router::routing_timeouts::plan::RouterTimeouts;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreSettings};
use betterlite_router::static_eligibility::optional::PreCallError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Schedulers as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, RouterError, RouterStream,
};
use rstest::rstest;

use super::support::{chat_request, lock, server_error, text, two_deployments};
use crate::completion_ports::error_classes::{pre_call_error, scheduler_error};
use crate::completion_ports::fallback_support::fallback_error;
use crate::completion_ports::scheduler::{SchedulerAdapter, SchedulerConfig};

fn plain(error: &RouterError) -> bool {
    matches!(error.class, ErrorClass::Unclassified(_))
}

// an expired deadline is litellm.Timeout, 408, and a malformed timeout field stays a plain error
#[rstest]
#[case::deadline(TimeoutError::DeadlineExpired, true)]
#[case::attempt(TimeoutError::AttemptExpired, true)]
#[case::not_finite(TimeoutError::NotFinite { field: String::from("timeout"), seconds: f64::NAN }, false)]
fn fallback_timeouts_are_408(#[case] timeout: TimeoutError, #[case] expired: bool) {
    let message = timeout.to_string();
    let error = fallback_error(FallbackError::Timeout(timeout));
    assert_eq!(error.to_string(), message);
    assert_eq!(error.class.metadata().status_code == 408, expired);
    assert_eq!(plain(&error), !expired);
}

fn no_deployment(cooling: &[&str]) -> RoutingError {
    let cooldown_list = cooling.iter().map(|id| (*id).to_owned()).collect();
    let model_ids = vec![String::from("dep-a")];
    RoutingError::NoDeployment(NoDeployment::new(
        String::from("chat"),
        5.0_f64,
        true,
        cooldown_list,
        model_ids,
    ))
}

fn no_healthy() -> RoutingError {
    let model = String::from("chat");
    RoutingError::Catalog(CatalogLookupError::NoHealthyDeployments { model })
}

// the router's own 400s and its RouterRateLimitError keep the status the proxy answers with
#[rstest]
#[case::no_healthy(no_healthy(), 400, None)]
#[case::cooling(no_deployment(&["dep-a"]), 429, Some("all_deployments_in_cooldown"))]
#[case::rate_limited(no_deployment(&[]), 429, Some("rate_limit_error"))]
fn routing_failures_keep_their_status(
    #[case] routing: RoutingError,
    #[case] status: u16,
    #[case] error_type: Option<&str>,
) {
    let message = routing.to_string();
    let error = fallback_error(FallbackError::Routing(Box::new(routing)));
    assert_eq!(error.to_string(), message);
    let metadata = error.class.metadata();
    assert_eq!(metadata.status_code, status);
    assert_eq!(metadata.code, status.to_string());
    if let Some(name) = error_type {
        assert_eq!(metadata.error_type, WireField::Text(name.to_owned()));
    }
    assert_eq!(metadata.model.as_deref(), Some("chat"));
    assert_eq!(metadata.provider.as_deref(), Some(""));
}

#[test]
fn other_engine_failures_stay_plain() {
    let cancelled = fallback_error(FallbackError::Routing(Box::new(RoutingError::Cancelled)));
    assert!(plain(&cancelled));
    let invalid = fallback_error(FallbackError::InvalidField {
        field: String::from("fallbacks"),
        expected: "a list",
    });
    assert_eq!(
        invalid.to_string(),
        "the request field fallbacks must be a list"
    );
    assert_eq!(invalid.class.metadata().status_code, 400);
    let provider = fallback_error(FallbackError::Provider(Box::new(server_error())));
    assert_eq!(provider.class, server_error());
    let failed = pre_call_error(
        PreCallError::Failed {
            message: String::from("the check failed"),
        },
        "openai/gpt-4o",
    );
    assert_eq!(failed.to_string(), "the check failed");
    assert!(plain(&failed));
}

// Router.schedule_acompletion: litellm.Timeout(model, llm_provider "openai") once the queue wait runs out
#[test]
fn scheduler_failures_keep_their_class() {
    let timed_out = scheduler_error(SchedulerError::TimedOut {
        model: String::from("chat"),
        request_id: String::from("req-1"),
    });
    assert_eq!(
        timed_out.to_string(),
        "Request timed out while polling queue"
    );
    let metadata = timed_out.class.metadata();
    assert_eq!(metadata.status_code, 408);
    assert_eq!(metadata.model.as_deref(), Some("chat"));
    assert_eq!(metadata.provider.as_deref(), Some("openai"));
    let provider = scheduler_error(SchedulerError::Provider {
        error: Box::new(server_error()),
        priority: 0,
    });
    assert_eq!(provider.class, server_error());
    let full = SchedulerError::QueueFull {
        model: String::from("chat"),
        limit: 1,
    };
    let message = full.to_string();
    let queued = scheduler_error(full);
    assert_eq!(queued.to_string(), message);
    assert!(plain(&queued));
}

struct Chunks {
    chunks: VecDeque<Json>,
    hidden: JsonObject,
    closed: Arc<Mutex<bool>>,
}

#[async_trait]
impl RouterStream for Chunks {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(self.chunks.pop_front())
    }

    async fn close(&mut self) {
        *lock(&self.closed) = true;
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }
}

struct Answers(Mutex<Option<AsyncAnswer>>);

#[async_trait]
impl AsyncAttempt for Answers {
    async fn call(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.0)
            .take()
            .ok_or_else(|| RouterError::from("the attempt answers once"))
    }
}

fn scheduler() -> RequestScheduler {
    let settings = StoreSettings {
        max_size_in_memory: None,
        default_ttl_seconds: None,
        max_size_per_item: Some(1024),
        loaded_max_size_per_item_kib: 1024,
    };
    let local = RoutingValueStore::new(settings, Arc::new(|| 0.0_f64)).unwrap();
    let ids = Arc::new(|| String::from("generated"));
    RequestScheduler::new(local, None, SchedulerSettings::default(), ids)
}

async fn scheduled(answer: AsyncAnswer, priority: i64) -> Result<AsyncAnswer, RouterError> {
    let adapter = SchedulerAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(SchedulerConfig {
            scheduler: Some(Arc::new(scheduler())),
            timeouts: RouterTimeouts {
                timeout: Seconds(600.0_f64),
                stream_timeout: None,
                request_timeout: None,
                default_stream_timeout: None,
            },
        }),
    };
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(Answers(Mutex::new(Some(answer))));
    adapter
        .schedule(chat_request("chat"), priority, attempt)
        .await
}

fn object(entries: &[(&str, Json)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

const USED: &str = "x-litellm-request-prioritization-used";

// a scheduled stream keeps its chunks and hidden params, and its additional headers gain the prioritization header
#[rstest]
#[case::no_headers(None)]
#[case::own_headers(Some(object(&[("x-own", text("1"))])))]
#[tokio::test]
async fn scheduled_streams_carry_the_stamp(#[case] own: Option<JsonObject>) {
    let mut hidden = object(&[("model_id", text("dep-a"))]);
    let mut expected_headers = own.clone().unwrap_or_default();
    expected_headers.insert(String::from(USED), Json::Bool(true));
    if let Some(headers) = own {
        hidden.insert(String::from("additional_headers"), Json::Object(headers));
    }
    let closed = Arc::new(Mutex::new(false));
    let stream = Chunks {
        chunks: VecDeque::from([text("chunk")]),
        hidden,
        closed: Arc::clone(&closed),
    };
    let answer = scheduled(AsyncAnswer::Stream(Box::new(stream)), 0)
        .await
        .unwrap();
    let AsyncAnswer::Stream(mut stamped) = answer else {
        panic!("a scheduled stream comes back as a stream");
    };
    let expected = object(&[
        ("model_id", text("dep-a")),
        ("additional_headers", Json::Object(expected_headers)),
    ]);
    assert_eq!(stamped.hidden_params(), expected);
    assert_eq!(stamped.next_chunk().await.unwrap(), Some(text("chunk")));
    assert_eq!(stamped.next_chunk().await.unwrap(), None);
    stamped.close().await;
    assert!(*lock(&closed));
}

#[tokio::test]
async fn scheduled_bodies_carry_the_stamp_in_hidden_params() {
    let body = Json::Object(object(&[("id", text("resp-1"))]));
    let answer = scheduled(AsyncAnswer::Response(Box::new(body)), 0)
        .await
        .unwrap();
    let AsyncAnswer::Response(stamped) = answer else {
        panic!("a scheduled body comes back as a body");
    };
    let headers = object(&[(USED, Json::Bool(true))]);
    let hidden = object(&[("additional_headers", Json::Object(headers))]);
    let expected = object(&[
        ("id", text("resp-1")),
        ("_hidden_params", Json::Object(hidden)),
    ]);
    assert_eq!(*stamped, Json::Object(expected));
    let other = scheduled(AsyncAnswer::Response(Box::new(text("plain"))), 0)
        .await
        .unwrap();
    let AsyncAnswer::Response(untouched) = other else {
        panic!("a body without hidden params comes back as it was");
    };
    assert_eq!(*untouched, text("plain"));
}

#[rstest]
#[case::negative(-1_i64)]
#[case::too_high(256_i64)]
#[tokio::test]
async fn out_of_range_priorities_are_refused(#[case] priority: i64) {
    let answer = AsyncAnswer::Response(Box::new(text("plain")));
    let Err(error) = scheduled(answer, priority).await else {
        panic!("a priority outside 0..=255 never reaches the queue");
    };
    let expected = format!("the request priority {priority} is out of range");
    assert!(error.to_string().starts_with(&expected));
}

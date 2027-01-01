use futures_util::{StreamExt as _, stream};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::request_scheduler::Settings as SchedulerSettings;
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::{FallbackStream as _, PrimaryStream as _};
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::request_scheduler::error::SchedulerError;
use betterlite_router::request_scheduler::flow::FlowItem;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreSettings};
use betterlite_router::static_eligibility::error::EligibilityError;
use betterlite_router::static_eligibility::optional::PreCallError;
use betterlite_router::static_eligibility::tokens::ContextWindowExceeded;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::ChatStream;
use betterlite_sdk::router_completion::ports::{
    ErrorStamps as _, Schedulers as _, StreamWrappers as _,
};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, DeploymentSlot, FallbackRun, RouterError, RouterStream,
    StreamTakeover,
};
use futures_util::FutureExt as _;
use rstest::rstest;

use super::support::{
    Absent, chat_request, fallbacks_adapter, lock, router_timeouts, server_error, text,
    two_deployments, with_backup,
};
use super::{NO_ROUTER, stamped_deployment};
use crate::completion_ports::error_classes::{pre_call_error, scheduler_error};
use crate::completion_ports::fallback_support::{fallback_error, provider_failure};
use crate::completion_ports::scheduler::{SchedulerAdapter, SchedulerConfig};
use crate::completion_ports::stamps::StampsAdapter;
use crate::completion_ports::stream_codec::ChunkError;
use crate::completion_ports::stream_wrapper::{PrimarySource, RouterFallbackStream};
use crate::completion_ports::streams::StreamsAdapter;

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
    let provider = fallback_error(FallbackError::Provider(Box::new(provider_failure(
        RouterError::from(server_error()),
    ))));
    assert_eq!(provider.class, server_error());
    let failed = pre_call_error(
        &PreCallError::Failed {
            message: String::from("the check failed"),
        },
        "openai/gpt-4o",
    );
    assert_eq!(failed.to_string(), "the check failed");
    assert!(plain(&failed));
}

#[test]
fn fallback_context_window_eligibility_keeps_its_class() {
    let exceeded = ContextWindowExceeded {
        causes: String::from("Model=openai/gpt-4o, Max Input Tokens=1200, Got=1600"),
    };
    let message = format!("litellm._pre_call_checks: {exceeded}");
    let routing = RoutingError::Eligibility(EligibilityError::ContextWindow(exceeded));
    let error = fallback_error(FallbackError::Routing(Box::new(routing)));
    assert_eq!(error.to_string(), message);
    assert!(matches!(error.class, ErrorClass::ContextWindowExceeded(_)));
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
    items: VecDeque<Json>,
    hidden: JsonObject,
    closed: Arc<Mutex<bool>>,
}

#[async_trait]
impl RouterStream for Chunks {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(self.items.pop_front())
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
            timeouts: router_timeouts(),
        }),
    };
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(Answers(Mutex::new(Some(answer))));
    adapter
        .schedule(chat_request("chat"), priority, attempt)
        .await
}

#[rstest]
#[case::available("chat", true)]
#[case::no_deployments("missing", false)]
#[tokio::test]
async fn queue_bypass_requires_capacity(#[case] model: &str, #[case] ready: bool) {
    let queue = Arc::new(scheduler());
    let head = FlowItem {
        priority: 0,
        request_id: String::from("first"),
        model: model.to_owned(),
    };
    queue.add_request(&head).await.unwrap();
    let adapter = SchedulerAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(SchedulerConfig {
            scheduler: Some(Arc::clone(&queue)),
            timeouts: router_timeouts(),
        }),
    };
    let body = AsyncAnswer::Response(Box::new(text("served")));
    let attempt = Arc::new(Answers(Mutex::new(Some(body))));
    let result = adapter
        .schedule(chat_request(model), 1, attempt)
        .now_or_never();
    if ready {
        result.unwrap().unwrap();
    } else {
        assert!(result.is_none());
    }
    assert!(queue.peek(&head.request_id, model).await.unwrap().value);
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
        items: VecDeque::from([text("chunk")]),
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

fn stream_chunk() -> Json {
    serde_json::from_str(
        r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"hi"}}]}"#,
    )
    .unwrap()
}

#[tokio::test]
async fn primary_failure_keeps_output() {
    let mut primary = PrimarySource {
        items: stream::iter([stream_chunk(), Json::Null, stream_chunk()])
            .map(Ok)
            .boxed(),
        model: String::from("gpt-4o"),
        provider: Some(String::from("openai")),
        produced: String::new(),
        emitted: false,
    };
    let first = primary.next_item().await.unwrap().unwrap();
    assert_eq!(first.chunk.id, "c");
    let failure = primary.next_item().await.unwrap_err();
    let ErrorClass::MidStreamFallback(details) = failure.class else {
        panic!("a malformed chunk carries the output generated before it failed");
    };
    assert!(!details.is_pre_first_chunk);
    assert_eq!(details.generated_content, "hi");
    primary.close().await;
    assert_eq!(primary.next_item().await.unwrap(), None);
}

// _handle_stream_fallback_error raises as mapped when the status the provider sent is a non-429 4xx, whatever the mapped class says
#[rstest]
#[case::below_the_range(Some(399_u16), true)]
#[case::lowest_client_error(Some(400_u16), false)]
#[case::too_large(Some(413_u16), false)]
#[case::rate_limited(Some(429_u16), true)]
#[case::highest_client_error(Some(499_u16), false)]
#[case::server_error(Some(500_u16), true)]
#[case::no_status(None, true)]
#[tokio::test]
async fn primary_error_status_decides_the_fallback(
    #[case] original_status: Option<u16>,
    #[case] falls_back: bool,
) {
    let failed = ChunkError {
        error: Box::new(RouterError::from(server_error())),
        original_status,
    };
    let mut primary = PrimarySource {
        items: stream::iter([Err(failed)]).boxed(),
        model: String::from("gpt-4o"),
        provider: Some(String::from("openai")),
        produced: String::new(),
        emitted: false,
    };
    let failure = primary.next_item().await.unwrap_err();
    assert_eq!(
        matches!(failure.class, ErrorClass::MidStreamFallback(_)),
        falls_back
    );
    assert_eq!(failure.original.is_some(), falls_back);
    if !falls_back {
        assert_eq!(failure.class, server_error());
    }
}

#[tokio::test]
async fn fallback_forwards_headers() {
    let headers = object(&[("x-backup", text("yes"))]);
    let hidden = object(&[("additional_headers", Json::Object(headers.clone()))]);
    let closed = Arc::new(Mutex::new(false));
    let mut fallback = RouterFallbackStream {
        stream: Box::new(Chunks {
            items: VecDeque::from([stream_chunk()]),
            hidden: hidden.clone(),
            closed: Arc::clone(&closed),
        }),
    };
    assert_eq!(fallback.hidden_params(), hidden);
    assert_eq!(fallback.response_headers(), Some(headers));
    let item = fallback.next_item().await.unwrap().unwrap();
    assert_eq!(item.chunk.id, "c");
    fallback.close().await;
    assert!(*lock(&closed));
}

struct Slot(Arc<AtomicUsize>);

impl DeploymentSlot for Slot {
    fn release(self: Box<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn takeover(releases: Arc<AtomicUsize>, stream: Chunks) -> Box<StreamTakeover> {
    let answer = AsyncAnswer::Stream(Box::new(stream));
    let request = chat_request("chat");
    Box::new(StreamTakeover {
        stream: ChatStream {
            model_response: Json::List(vec![Json::Null]),
            json_mode: false,
            converted_from_mock: false,
            additional_headers: JsonObject::new(),
        },
        messages: request.get("messages").unwrap().clone(),
        model: String::from("gpt-4o"),
        provider: Some(String::from("openai")),
        hidden: object(&[("model_id", text("primary"))]),
        slot: Some(Box::new(Slot(releases))),
        run: FallbackRun {
            request,
            fallbacks: serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap(),
            context_window_fallbacks: Json::Null,
            content_policy_fallbacks: Json::Null,
            include_fallback_errors: false,
            caller: None,
        },
        attempt: Arc::new(Answers(Mutex::new(Some(answer)))),
    })
}

#[tokio::test]
async fn failed_stream_hands_over_slot() {
    let router = with_backup();
    let adapter = StreamsAdapter {
        source: Arc::new(Arc::clone(&router)),
        fallbacks: Arc::new(fallbacks_adapter(router)),
    };
    let releases = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(Mutex::new(false));
    let replacement = Chunks {
        items: VecDeque::from([stream_chunk()]),
        hidden: object(&[("model_id", text("backup"))]),
        closed: Arc::clone(&closed),
    };
    let mut stream = adapter.wrap(takeover(Arc::clone(&releases), replacement));
    assert_eq!(releases.load(Ordering::SeqCst), 0);
    let Some(Json::Object(mut chunk)) = stream.next_chunk().await.unwrap() else {
        panic!("missing replacement chunk");
    };
    let hidden = chunk.shift_remove("_hidden_params");
    assert_eq!(hidden, Some(Json::Object(stream.hidden_params())));
    assert_eq!(Json::Object(chunk), stream_chunk());
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(
        stream.hidden_params().get("model_id"),
        Some(&text("backup"))
    );
    assert!(!*lock(&closed));
    stream.close().await;
    assert!(*lock(&closed));
    assert_eq!(releases.load(Ordering::SeqCst), 1);
}

#[rstest]
#[tokio::test]
async fn missing_router_releases_slot(#[values(false, true)] close_first: bool) {
    let adapter = StreamsAdapter {
        source: Arc::new(Absent),
        fallbacks: Arc::new(fallbacks_adapter(two_deployments())),
    };
    let releases = Arc::new(AtomicUsize::new(0));
    let replacement = Chunks {
        items: VecDeque::new(),
        hidden: JsonObject::new(),
        closed: Arc::new(Mutex::new(false)),
    };
    let mut stream = adapter.wrap(takeover(Arc::clone(&releases), replacement));
    assert_eq!(
        stream.hidden_params().get("model_id"),
        Some(&text("primary"))
    );
    if close_first {
        stream.close().await;
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }
    let error = stream.next_chunk().await.unwrap_err();
    assert_eq!(error.to_string(), NO_ROUTER);
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    stream.close().await;
    assert_eq!(releases.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::absent(None, "45.5")]
#[case::existing(Some("12"), "12")]
fn provider_timeout_defaults_to_the_selected_attempt(
    #[case] prior: Option<&str>,
    #[case] expected: &str,
) {
    let stamps = StampsAdapter {
        source: Arc::new(two_deployments()),
    };
    let mut request = chat_request("chat");
    request.insert("timeout".to_owned(), serde_json::from_str("45.5").unwrap());
    let mut error = RouterError::from(server_error());
    error.timeout = prior.map(|raw| Box::new(serde_json::from_str(raw).unwrap()));
    stamps.stamp(&mut error, &stamped_deployment(None), &request);
    assert_eq!(
        error.timeout.as_deref(),
        Some(&serde_json::from_str::<Json>(expected).unwrap())
    );
}

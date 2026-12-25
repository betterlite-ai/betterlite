use super::RESPONSE;
use crate::api::responses_routes::handler::create;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::routing::post;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{HeaderValue, Request},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_poll_state::{
    cache::{PollingCache, PollingCacheError},
    record::{PollRecord, PolledResponse},
    store::ResponsePollingStore,
};
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use betterlite_models::decisions::Json;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::runtime::Builder;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[derive(Default)]
struct Cache {
    writes: Mutex<Vec<(String, String, i64)>>,
}
#[async_trait]
impl PollingCache for Cache {
    async fn read(&self, key: &str) -> Result<Option<Vec<u8>>, PollingCacheError> {
        Ok(self
            .writes
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(written, _, _)| written == key)
            .map(|(_, value, _)| value.as_bytes().to_vec()))
    }
    async fn write(&self, key: &str, value: &str, ttl: i64) -> Result<(), PollingCacheError> {
        self.writes
            .lock()
            .unwrap()
            .push((key.to_owned(), value.to_owned(), ttl));
        Ok(())
    }
    async fn delete(&self, key: &str) -> Result<i64, PollingCacheError> {
        self.writes
            .lock()
            .unwrap()
            .retain(|(written, _, _)| written != key);
        Ok(1)
    }
}

// A worker that never yields starves a runtime it shares with the test, so the run gets its own.
#[test]
fn queued_owner_ttl_and_detached_provider() {
    let (app, upstream, cache, tasks, _server) = polling_fixture();
    let (request, fingerprint) = owner_request();
    let (sender, receiver) = mpsc::sync_channel(1);
    let _runner = thread::Builder::new()
        .name("polling-run".to_owned())
        .spawn(move || {
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let response = app.oneshot(request).await.unwrap();
                assert_eq!(response.status().as_u16(), 200);
                let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
                let Json::Object(queued) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
                    panic!("expected queued response")
                };
                let id = assert_queued_response(&queued).to_owned();
                tasks.close();
                timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
                sender.send((queued, id)).unwrap();
            });
        })
        .unwrap();
    let (queued, id) = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("the background worker never finished the response");
    assert_poll_records(&cache, &queued, &id, &fingerprint);
    let captured = upstream.finish().unwrap();
    assert_eq!(captured.line, "POST /v1/responses HTTP/1.1");
    let Json::Object(fields) = serde_json::from_str::<Json>(&captured.body).unwrap() else {
        panic!("expected request")
    };
    assert_eq!(fields.get("stream"), Some(&Json::Bool(true)));
    assert!(!fields.contains_key("background"));
}

// The worker runs the same handler and stream as a foreground create, so its terminal event logs on the request's state.
#[test]
fn responses_success_log_background_create_logs_once_when_its_stream_completes() {
    let (app, upstream, _cache, tasks, server) = polling_fixture();
    let seen = Arc::new(SeenSuccesses::default());
    let (mut request, _fingerprint) = owner_request();
    request.headers_mut().insert(
        "x-litellm-call-id",
        HeaderValue::from_static("call-background"),
    );
    let (sender, receiver) = mpsc::sync_channel(1);
    let _runner = thread::Builder::new()
        .name("polling-log".to_owned())
        .spawn(move || {
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                // the wiring's first read starts the logging worker, which needs this runtime running
                record_successes(&server, &seen);
                let response = app.oneshot(request).await.unwrap();
                assert_eq!(response.status().as_u16(), 200);
                tasks.close();
                timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
                drain_tasks(&server).await;
                sender.send(seen.logged()).unwrap();
            });
        })
        .unwrap();
    let logged = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("the background worker never logged");
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0].call_id, "call-background");
    upstream.finish().unwrap();
}

struct RejectAdmission;
#[async_trait]
impl PreCall<UserAPIKeyAuth> for RejectAdmission {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.route_type, RouteType::Responses);
        assert!(input.model.is_none());
        Err(PreCallError {
            data: input.data,
            failure: PreCallFailure::Http {
                status: 429,
                detail: serde_json::from_str(r#""slow down""#).unwrap(),
            },
        })
    }
}

#[tokio::test]
async fn admission_failure_precedes_polling_identity_and_cache() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: all\n")
    .unwrap();
    let mut services = super::blocked_create_body_and_stream::services(&config);
    services.pre_call = Arc::new(RejectAdmission);
    let cache = Arc::new(Cache::default());
    let mut server = state_for(&config);
    Arc::get_mut(&mut server).unwrap().responses_polling = Arc::new(ResponsePollingStore {
        cache: Some(Arc::<Cache>::clone(&cache)),
        ttl: 17,
        limits: ApiLimits::default(),
    });
    services.server = server;
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(services));
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":"hello","background":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 429);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(
        r#"{"error":{"message":"slow down","type":"rate_limit_error","param":null,"code":"429"}}"#,
    )
    .unwrap();
    assert_eq!(actual, expected);
    assert!(cache.writes.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[case::missing_input(
    r#"{"model":"gpt-4o","background":true}"#,
    400,
    "Missing required parameter"
)]
#[case::missing_tracker(
    r#"{"model":"gpt-4o","input":"hello","background":true}"#,
    500,
    "Internal server error"
)]
#[tokio::test]
async fn polling_requires_input_and_tracked_worker(
    #[case] body: &str,
    #[case] status: u16,
    #[case] message: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: all\n")
    .unwrap();
    let mut services = super::blocked_create_body_and_stream::services(&config);
    let cache = Arc::new(Cache::default());
    let mut server = state_for(&config);
    Arc::get_mut(&mut server).unwrap().responses_polling = Arc::new(ResponsePollingStore {
        cache: Some(Arc::<Cache>::clone(&cache)),
        ttl: 17,
        limits: ApiLimits::default(),
    });
    services.server = server;
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(services));
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(String::from_utf8(bytes.to_vec()).unwrap().contains(message));
    assert!(cache.writes.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[case::router("router_settings:\n  redis_url:")]
#[case::cache("litellm_settings:\n  cache_params:\n    url:")]
#[tokio::test]
async fn redis_polling_round_trip_and_ttl(#[case] location: &str) {
    use crate::api::responses_routes::polling::store;
    use betterlite_core::api::responses_poll_state::{access::PollAccess, store::NewPollRequest};
    use betterlite_redis_fixture::server::RedisFixture;
    let redis = RedisFixture::start().await.unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("{location} '{}'\n", redis.as_ref()))
    .unwrap();
    let mut polling = store(&config);
    Arc::get_mut(&mut polling).unwrap().ttl = 17;
    let id = "litellm_poll_round_trip";
    assert_poll_absent(&polling, id).await;
    let queued = polling
        .create_initial_state(NewPollRequest {
            polling_id: id,
            created_at: 1_741_476_542,
            metadata: None,
            owner: None,
        })
        .await
        .unwrap();
    let loaded = polling
        .get_state(id, PollAccess::AuthDisabled)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded, queued);
    assert_redis_ttl(redis.as_ref(), id).await;
    assert!(polling.delete_polling(id).await.unwrap());
    assert_poll_absent(&polling, id).await;
}

#[rstest::rstest]
#[case::provider_match(
    "[openai]",
    "[]",
    true,
    r#"{"model":"matched","background":true}"#,
    true
)]
#[case::provider_mismatch(
    "[openai]",
    "[]",
    true,
    r#"{"model":"other","background":true}"#,
    false
)]
#[case::no_cache("all", "[]", false, r#"{"model":"matched","background":true}"#, false)]
#[case::native(
    "all",
    "[matched]",
    true,
    r#"{"model":"matched","background":true}"#,
    false
)]
#[case::disabled("[]", "[]", true, r#"{"model":"matched","background":true}"#, false)]
#[case::foreground("all", "[]", true, r#"{"model":"matched"}"#, false)]
#[case::not_boolean("all", "[]", true, r#"{"model":"matched","background":1}"#, false)]
#[case::missing_model("[openai]", "[]", true, r#"{"background":true}"#, false)]
fn raw_polling_selection(
    #[case] selector: &str,
    #[case] native: &str,
    #[case] cache: bool,
    #[case] body: &str,
    #[case] expected: bool,
) {
    use crate::api::responses_routes::polling::selected;
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: matched\n    litellm_params: {{model: openai/gpt-4o}}\n  - model_name: other\n    litellm_params: {{model: anthropic/claude-3}}\nlitellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: {selector}\n      native_background_mode: {native}\n"
    )).unwrap();
    let mut services = super::blocked_create_body_and_stream::services(&config);
    let mut server = state_for(&config);
    Arc::get_mut(&mut server).unwrap().responses_polling = Arc::new(ResponsePollingStore {
        cache: cache.then_some(Arc::new(Cache::default())),
        ttl: 17,
        limits: ApiLimits::default(),
    });
    services.server = server;
    assert_eq!(
        selected(&services, &serde_json::from_str(body).unwrap()),
        expected
    );
}

#[tokio::test]
async fn detached_inbound_never_observes_client_disconnect() {
    use crate::api::responses_routes::polling::Disconnected;
    use betterlite_core::api::responses_poll_stream::ports::ClientInbound as _;
    use futures_util::FutureExt as _;
    assert!(Disconnected.receive().now_or_never().is_none());
}

fn polling_fixture() -> (Router, Serving, Arc<Cache>, TaskTracker, Arc<ServerState>) {
    let stream = format!(
        "data: {{\"type\":\"response.completed\",\"response\":{RESPONSE}}}\n\ndata: [DONE]\n\n"
    );
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::from_millis(20),
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: all\n      ttl: 17\n", upstream.address
    )).unwrap();
    let mut state = state_for(&config);
    let cache = Arc::new(Cache::default());
    Arc::get_mut(&mut state).unwrap().responses_polling = Arc::new(ResponsePollingStore {
        cache: Some(Arc::<Cache>::clone(&cache)),
        ttl: config.sections.responses_poll_state.ttl,
        limits: ApiLimits::default(),
    });
    let tasks = TaskTracker::new();
    let mut services = super::blocked_create_body_and_stream::services(&config);
    services.server = Arc::clone(&state);
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(services))
        .layer(Extension(tasks.clone()));
    (app, upstream, cache, tasks, state)
}

fn owner_request() -> (Request<Body>, String) {
    let caller = caller_through_key_stage(r#"{"user_id":"owner-a","team_id":"team-a"}"#);
    let fingerprint = caller
        .principal
        .credential_ref
        .key_id
        .as_deref()
        .or(caller.principal.credential_ref.token_id.as_deref())
        .unwrap_or_default()
        .to_owned();
    let mut request = Request::post("/v1/responses").header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-4o","input":"hello","background":true,"metadata":{"trace":"a","owner":"forged"}}"#)).unwrap();
    request.extensions_mut().insert(caller);
    (request, fingerprint)
}

fn assert_queued_response(queued: &PolledResponse) -> &str {
    assert_eq!(
        queued.get("status"),
        Some(&Json::Text(String::from("queued")))
    );
    assert_eq!(queued.get("output"), Some(&Json::List(Vec::new())));
    assert_eq!(queued.get("usage"), Some(&Json::Null));
    let Some(Json::Text(id)) = queued.get("id") else {
        panic!("expected polling id")
    };
    uuid::Uuid::parse_str(id.strip_prefix("litellm_poll_").unwrap()).unwrap();
    id
}

fn assert_poll_records(cache: &Cache, queued: &PolledResponse, id: &str, fingerprint: &str) {
    let writes = cache.writes.lock().unwrap();
    assert!(writes.iter().all(|(_, _, ttl)| *ttl == 17));
    let (key, initial, _) = writes.first().unwrap();
    assert_eq!(key, &format!("litellm:polling:response:{id}"));
    let record: PollRecord = serde_json::from_str(initial).unwrap();
    assert_eq!(&record.response, queued);
    let completed: PollRecord = serde_json::from_str(&writes.last().unwrap().1).unwrap();
    assert_completed_record(&completed);
    let owner = record.owner.unwrap();
    assert_eq!(owner.user_id, "owner-a");
    assert_eq!(owner.team_id, "team-a");
    assert_eq!(owner.key_fingerprint, fingerprint);
    let Some(Json::Object(metadata)) = queued.get("metadata") else {
        panic!("metadata lost")
    };
    assert_eq!(metadata.get("trace"), Some(&Json::Text(String::from("a"))));
    assert_eq!(
        metadata.get("owner"),
        Some(&Json::Text(String::from("forged")))
    );
    drop(writes);
}

fn assert_completed_record(completed: &PollRecord) {
    assert_eq!(
        completed.response.get("status"),
        Some(&Json::Text(String::from("completed")))
    );
    let Some(Json::Object(usage)) = completed.response.get("usage") else {
        panic!("expected usage")
    };
    assert_eq!(
        usage.get("input_tokens"),
        Some(&Json::Number(serde_json::Number::from(2_i32)))
    );
    assert_eq!(
        usage.get("output_tokens"),
        Some(&Json::Number(serde_json::Number::from(3_i32)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(serde_json::Number::from(5_i32)))
    );
}

async fn assert_redis_ttl(url: &str, id: &str) {
    let mut connection = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let ttl: i64 = redis::cmd("TTL")
        .arg(format!("litellm:polling:response:{id}"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!((16..=17).contains(&ttl));
}

async fn assert_poll_absent(polling: &ResponsePollingStore, id: &str) {
    use betterlite_core::api::responses_poll_state::access::PollAccess;
    assert!(
        polling
            .get_state(id, PollAccess::AuthDisabled)
            .await
            .unwrap()
            .is_none()
    );
}

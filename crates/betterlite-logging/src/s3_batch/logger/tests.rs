#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use http::Method;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::time::{advance, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::aws_credentials::tests::{EnvironmentChain, RecordingAwsCredentials};
use crate::aws_credentials::{AwsCredentials, CredentialRequest};
use crate::callback_logger::CallbackLogger as _;
use betterlite_config::loader::EnvironmentLookup;
use tokio::task::yield_now;

use crate::audit::payload::StandardAuditLogPayload;
use crate::callback_logger::event::LoggerEvent;
use crate::fields::payload::StandardLoggingPayload;
use crate::s3_batch::Element;
use crate::s3_batch::flush::SystemMonotonic;
use crate::s3_batch::logger::{S3BatchDeps, S3BatchLogger};
use crate::s3_transport::batch_element::ContentType;
use crate::s3_transport::download::EMPTY_SHA256;
use crate::s3_transport::error::S3TransportError;
use crate::s3_transport::options::PartitionGranularity;
use crate::s3_transport::signing::Clock;
use crate::s3_transport::transport::{S3HttpClient, S3Request, S3Response};
use crate::s3_v2::parameters::resolve_s3_parameters;
use crate::s3_v2::source::Source;
use crate::spend_bodies::support::Fields;
use betterlite_models::decisions::Json;

const PAYLOAD: &str = r#"{
    "id": "s3-model-event",
    "trace_id": "",
    "session_id": "",
    "call_type": "completion",
    "response_cost": 0.1,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 30,
    "prompt_tokens": 10,
    "completion_tokens": 20,
    "startTime": 1234567890.0,
    "endTime": 1234567891.0,
    "completionStartTime": 1234567890.5,
    "response_time": 0.0,
    "model_map_information": {},
    "model": "gpt-3.5-turbo",
    "api_base": "https://api.openai.com",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {}
}"#;

#[derive(Debug, Default)]
struct ScriptedClient {
    replies: Mutex<VecDeque<u16>>,
    bodies: Mutex<VecDeque<Vec<u8>>>,
    sent: Mutex<Vec<S3Request>>,
}

impl ScriptedClient {
    fn with_replies(replies: &[u16]) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.iter().copied().collect()),
            bodies: Mutex::new(VecDeque::new()),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn with_object(status: u16, body: &str) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(VecDeque::from([status])),
            bodies: Mutex::new(VecDeque::from([body.as_bytes().to_vec()])),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|request| request.url.clone())
            .collect()
    }

    fn header(&self, name: &str) -> Option<String> {
        let sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        let first = sent.first()?.clone();
        drop(sent);
        first
            .headers
            .into_iter()
            .find(|(key, _value)| key.eq_ignore_ascii_case(name))
            .map(|(_key, value)| value)
    }
}

impl S3HttpClient for ScriptedClient {
    fn send(
        &self,
        request: S3Request,
    ) -> Pin<Box<dyn Future<Output = Result<S3Response, S3TransportError>> + Send + '_>> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        let status = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(200);
        let body = self
            .bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        Box::pin(async move { Ok(S3Response { status, body }) })
    }
}

#[derive(Debug)]
struct FixedClock(SystemTime);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

fn source(extra: &str) -> Source<()> {
    serde_json::from_str(&format!(
        r#"{{"s3_bucket_name":"logs","s3_region_name":"us-east-1","s3_endpoint_url":"http://127.0.0.1:9000"{extra}}}"#
    ))
    .expect("the S3 source loads")
}

fn logger(
    client: Arc<ScriptedClient>,
    extra: &str,
    mut environment: BTreeMap<String, String>,
    cold_storage_logger: Option<&str>,
    lifecycle: Option<(&TaskTracker, &CancellationToken)>,
) -> Arc<S3BatchLogger> {
    let (tasks, shutdown) = lifecycle.map_or_else(
        || (None, CancellationToken::new()),
        |(tracker, token)| (Some(tracker.clone()), token.clone()),
    );
    environment
        .entry("AWS_ACCESS_KEY_ID".to_owned())
        .or_insert_with(|| "DEFAULTKEYID".to_owned());
    environment
        .entry("AWS_SECRET_ACCESS_KEY".to_owned())
        .or_insert_with(|| "defaultsecret".to_owned());
    let aws: Arc<dyn AwsCredentials> = Arc::new(EnvironmentChain::new(environment.clone()));
    let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(environment);
    let parameters =
        resolve_s3_parameters::<()>(&Source::default(), &source(extra), None, lookup.as_ref());
    S3BatchLogger::new(
        parameters,
        S3BatchDeps {
            client,
            clock: Arc::new(FixedClock(SystemTime::UNIX_EPOCH)),
            monotonic: Arc::new(SystemMonotonic::default()),
            environment: lookup,
            aws,
            throttle_observer: None,
            cold_storage_logger: cold_storage_logger.map(str::to_owned),
            tasks,
            shutdown,
        },
    )
    .expect("the logger builds")
}

fn deps(
    client: Arc<ScriptedClient>,
    environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    aws: Arc<dyn AwsCredentials>,
) -> S3BatchDeps {
    S3BatchDeps {
        client,
        clock: Arc::new(FixedClock(SystemTime::UNIX_EPOCH)),
        monotonic: Arc::new(SystemMonotonic::default()),
        environment,
        aws,
        throttle_observer: None,
        cold_storage_logger: None,
        tasks: None,
        shutdown: CancellationToken::new(),
    }
}

fn first_request(recorded: &RecordingAwsCredentials) -> CredentialRequest {
    recorded.requests.lock().expect("the requests lock")[0].clone()
}

fn event(text: &str) -> Arc<LoggerEvent> {
    let payload: StandardLoggingPayload =
        serde_json::from_str(text).expect("the payload is a standard logging payload");
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}

#[tokio::test]
async fn callback_logger_queues_model_events() {
    let client = ScriptedClient::with_replies(&[]);
    let logger = logger(Arc::clone(&client), "", BTreeMap::new(), None, None);
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    let sub_millisecond = PAYLOAD.replace("1234567890.0", "1234567890.123456");
    logger
        .async_log_failure_event(event(&sub_millisecond))
        .await
        .expect("the event is queued");
    assert_eq!(logger.callback_name(), "s3_v2");
    assert_eq!(logger.batch_size, 512);
    assert_eq!(logger.flush_interval, Duration::from_secs(10));
    let queued = logger.queue.snapshot();
    assert_eq!(queued.entries.len(), 2);
    assert_eq!(
        queued.entries[0].s3_object_key,
        "2009-02-13/time-23-31-30-000000_s3-model-event.json"
    );
    assert_eq!(
        queued.entries[0].s3_object_download_filename,
        "time-2009-02-13T23-31-30-000000_s3-model-event.json"
    );
    assert_eq!(
        queued.entries[1].s3_object_key,
        "2009-02-13/time-23-31-30-123456_s3-model-event.json"
    );
    assert_eq!(
        queued.entries[1].s3_object_download_filename,
        "time-2009-02-13T23-31-30-123456_s3-model-event.json"
    );
    assert_eq!(queued.entries[0].retrying_since, None);
    assert!(client.requests().is_empty());
    drop(logger);
}

#[tokio::test]
async fn callback_logger_timestamps_audit_events_with_its_clock() {
    let logger = logger(
        ScriptedClient::with_replies(&[]),
        "",
        BTreeMap::new(),
        None,
        None,
    );
    let audit = StandardAuditLogPayload {
        id: "audit-1".to_owned(),
        updated_at: "2026-01-02T03:04:05+00:00".to_owned(),
        changed_by: "admin".to_owned(),
        hashed_changed_by_api_key: "sk-key".to_owned(),
        action: "updated".to_owned(),
        table_name: "LiteLLM_TeamTable".to_owned(),
        object_id: "team-1".to_owned(),
        before_value: None,
        updated_values: None,
    };
    logger
        .async_log_audit_event(&audit)
        .await
        .expect("the audit record is queued");
    let queued = logger.queue.snapshot();
    assert_eq!(queued.entries.len(), 1);
    assert_eq!(
        queued.entries[0].s3_object_key,
        "audit_logs/1970-01-01/00-00-00_audit-1.json"
    );
    drop(logger);
}

#[tokio::test]
async fn callback_logger_uses_the_configured_partition_granularity() {
    let logger = logger(
        ScriptedClient::with_replies(&[]),
        "",
        BTreeMap::from([("S3_PARTITION_GRANULARITY".to_owned(), "hour".to_owned())]),
        None,
        None,
    );
    let mut cache = logger
        .partition_cache
        .lock()
        .expect("the partition cache is free");
    let resolved = cache.resolve(
        logger.parameters.connection.partition_granularity.as_ref(),
        logger.environment.as_ref(),
    );
    assert_eq!(resolved, PartitionGranularity::Hour);
    drop(cache);
    drop(logger);
}

#[tokio::test(start_paused = true)]
async fn callback_logger_flushes_on_the_interval() {
    let tracker = TaskTracker::new();
    let shutdown = CancellationToken::new();
    let client = ScriptedClient::with_replies(&[200]);
    let logger = logger(
        Arc::clone(&client),
        "",
        BTreeMap::new(),
        None,
        Some((&tracker, &shutdown)),
    );
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    yield_now().await;
    assert!(client.requests().is_empty());
    advance(Duration::from_secs(10)).await;
    yield_now().await;
    assert_eq!(client.requests().len(), 1);
    assert!(client.requests()[0].contains("logs"));
    shutdown.cancel();
    tracker.close();
    timeout(Duration::from_secs(1), tracker.wait())
        .await
        .expect("the flush loop stops on shutdown");
    drop(logger);
}

#[tokio::test(start_paused = true)]
async fn callback_logger_stops_on_shutdown() {
    let tracker = TaskTracker::new();
    let shutdown = CancellationToken::new();
    let client = ScriptedClient::with_replies(&[200]);
    let logger = logger(
        Arc::clone(&client),
        "",
        BTreeMap::new(),
        None,
        Some((&tracker, &shutdown)),
    );
    shutdown.cancel();
    tracker.close();
    timeout(Duration::from_secs(1), tracker.wait())
        .await
        .expect("the flush loop stops on shutdown");
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    advance(Duration::from_secs(30)).await;
    yield_now().await;
    assert!(client.requests().is_empty());
    assert_eq!(logger.queue.snapshot().entries.len(), 1);
    drop(logger);
}

#[tokio::test]
async fn callback_logger_queues_any_json_object() {
    let logger = logger(
        ScriptedClient::with_replies(&[]),
        "",
        BTreeMap::new(),
        None,
        None,
    );
    let payload: Json = serde_json::from_str(r#"{"id":"audit-1","action":"created"}"#)
        .expect("the audit record is JSON");
    logger.queue.enqueue(Element {
        payload,
        s3_object_key: "audit_logs/a.json".to_owned(),
        s3_object_download_filename: "audit-a.json".to_owned(),
        body: None,
        content_type: ContentType::Json,
        retrying_since: None,
    });
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("a model event shares the queue");
    assert_eq!(logger.queue.snapshot().entries.len(), 2);
    drop(logger);
}

#[tokio::test]
async fn callback_logger_reports_a_bad_payload_timestamp() {
    let logger = logger(
        ScriptedClient::with_replies(&[]),
        "",
        BTreeMap::new(),
        None,
        None,
    );
    let mut payload: StandardLoggingPayload =
        serde_json::from_str(PAYLOAD).expect("the payload loads");
    payload.start_time = rust_decimal::Decimal::MAX;
    let event = Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    });
    let error = logger.async_log_success_event(event).await;
    error.expect_err("a payload past the timestamp range fails");
    assert!(logger.queue.snapshot().entries.is_empty());
    drop(logger);
}

#[tokio::test]
async fn callback_logger_flush_uploads_and_empties_the_queue() {
    let client = ScriptedClient::with_replies(&[200]);
    let logger = logger(Arc::clone(&client), "", BTreeMap::new(), None, None);
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger.flush_queue().await.expect("the upload is delivered");
    let requests = client.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("127.0.0.1:9000"));
    assert!(requests[0].ends_with("2009-02-13/time-23-31-30-000000_s3-model-event.json"));
    assert!(logger.queue.snapshot().entries.is_empty());
    assert_eq!(logger.in_flight_flushes.load(Ordering::SeqCst), 0);
    drop(logger);
}

#[tokio::test]
async fn callback_logger_flush_keeps_a_rejected_event() {
    let client = ScriptedClient::with_replies(&[404]);
    let logger = logger(Arc::clone(&client), "", BTreeMap::new(), None, None);
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger
        .flush_queue()
        .await
        .expect_err("the upload is rejected");
    let kept = logger.queue.snapshot();
    assert_eq!(kept.entries.len(), 1);
    assert_eq!(kept.requeued_count, 1);
    assert_eq!(logger.in_flight_flushes.load(Ordering::SeqCst), 0);
    drop(logger);
}

#[tokio::test]
async fn callback_logger_signs_with_the_environment_credentials() {
    let client = ScriptedClient::with_replies(&[200]);
    let environment = BTreeMap::from([
        ("AWS_ACCESS_KEY_ID".to_owned(), "ENVKEYID".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "envsecret".to_owned()),
        ("AWS_SESSION_TOKEN".to_owned(), "envtoken".to_owned()),
    ]);
    let logger = logger(Arc::clone(&client), "", environment, None, None);
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger.flush_queue().await.expect("the upload is delivered");
    let authorization = client
        .header("authorization")
        .expect("the request is signed");
    assert!(authorization.contains("Credential=ENVKEYID/"));
    assert_eq!(
        client.header("x-amz-security-token").as_deref(),
        Some("envtoken")
    );
    drop(logger);
}

#[tokio::test]
async fn callback_logger_prefers_the_configured_credentials() {
    let client = ScriptedClient::with_replies(&[200]);
    let environment = BTreeMap::from([
        ("AWS_ACCESS_KEY_ID".to_owned(), "ENVKEYID".to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), "envsecret".to_owned()),
        ("AWS_SESSION_TOKEN".to_owned(), "envtoken".to_owned()),
    ]);
    let logger = logger(
        Arc::clone(&client),
        r#","s3_aws_access_key_id":"SRCKEYID","s3_aws_secret_access_key":"srcsecret","s3_aws_session_token":"srctoken""#,
        environment,
        None,
        None,
    );
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger.flush_queue().await.expect("the upload is delivered");
    let authorization = client
        .header("authorization")
        .expect("the request is signed");
    assert!(authorization.contains("Credential=SRCKEYID/"));
    assert_eq!(
        client.header("x-amz-security-token").as_deref(),
        Some("srctoken")
    );
    drop(logger);
}

#[tokio::test]
async fn a_logger_without_keys_asks_the_port_without_keys() {
    let recorded = Arc::new(RecordingAwsCredentials::default());
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(environment);
    let parameters =
        resolve_s3_parameters::<()>(&Source::default(), &source(""), None, lookup.as_ref());
    let port: Arc<dyn AwsCredentials> = Arc::<RecordingAwsCredentials>::clone(&recorded);
    let logger = S3BatchLogger::new(
        parameters,
        deps(ScriptedClient::with_replies(&[200]), lookup, port),
    )
    .expect("a logger without configured keys builds");
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger.flush_queue().await.expect("the upload is delivered");
    let CredentialRequest::GetCredentials(aws) = first_request(&recorded) else {
        panic!("the S3 v2 logger asks for get_credentials");
    };
    assert!(aws.access_key_id.is_none());
    assert!(aws.secret_access_key.is_none());
    assert!(aws.session_token.is_none());
    assert_eq!(aws.region_name.as_deref(), Some("us-east-1"));
    drop(logger);
}

#[tokio::test]
async fn a_lone_configured_key_travels_as_configured() {
    let recorded = Arc::new(RecordingAwsCredentials::default());
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(environment);
    let parameters = resolve_s3_parameters::<()>(
        &Source::default(),
        &source(r#","s3_aws_access_key_id":"SRCKEYID""#),
        None,
        lookup.as_ref(),
    );
    let port: Arc<dyn AwsCredentials> = Arc::<RecordingAwsCredentials>::clone(&recorded);
    let logger = S3BatchLogger::new(
        parameters,
        deps(ScriptedClient::with_replies(&[200]), lookup, port),
    )
    .expect("a half-configured key pair still builds");
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger.flush_queue().await.expect("the upload is delivered");
    let CredentialRequest::GetCredentials(aws) = first_request(&recorded) else {
        panic!("the S3 v2 logger asks for get_credentials");
    };
    assert_eq!(
        aws.access_key_id
            .as_ref()
            .expect("the configured key")
            .expose_secret(),
        "SRCKEYID"
    );
    assert!(aws.secret_access_key.is_none());
    assert_eq!(aws.region_name.as_deref(), Some("us-east-1"));
    drop(logger);
}

#[tokio::test]
async fn role_settings_reach_the_credential_port() {
    let recorded = Arc::new(RecordingAwsCredentials::default());
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let lookup: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(environment);
    let parameters = resolve_s3_parameters::<()>(
        &Source::default(),
        &source(r#","s3_aws_role_name":"role","s3_aws_web_identity_token":"identity""#),
        None,
        lookup.as_ref(),
    );
    let port: Arc<dyn AwsCredentials> = Arc::<RecordingAwsCredentials>::clone(&recorded);
    let logger = S3BatchLogger::new(
        parameters,
        deps(ScriptedClient::with_replies(&[200]), lookup, port),
    )
    .expect("the logger builds");
    logger
        .async_log_success_event(event(PAYLOAD))
        .await
        .expect("the event is queued");
    logger.flush_queue().await.expect("the upload is delivered");
    let CredentialRequest::GetCredentials(aws) = first_request(&recorded) else {
        panic!("the S3 v2 logger asks for get_credentials");
    };
    assert_eq!(aws.role_name.as_deref(), Some("role"));
    assert_eq!(
        aws.web_identity_token
            .as_ref()
            .expect("the web identity token")
            .expose_secret(),
        "identity"
    );
    assert_eq!(aws.region_name.as_deref(), Some("us-east-1"));
    drop(logger);
}

#[tokio::test]
async fn callback_logger_reads_the_batch_schedule_from_the_environment() {
    let tuned = logger(
        ScriptedClient::with_replies(&[]),
        "",
        BTreeMap::from([
            ("DEFAULT_S3_BATCH_SIZE".to_owned(), " 7 ".to_owned()),
            (
                "DEFAULT_S3_FLUSH_INTERVAL_SECONDS".to_owned(),
                "3".to_owned(),
            ),
        ]),
        None,
        None,
    );
    assert_eq!(tuned.batch_size, 7);
    assert_eq!(tuned.flush_interval, Duration::from_secs(3));
    let invalid = logger(
        ScriptedClient::with_replies(&[]),
        "",
        BTreeMap::from([
            ("DEFAULT_S3_BATCH_SIZE".to_owned(), "0".to_owned()),
            (
                "DEFAULT_S3_FLUSH_INTERVAL_SECONDS".to_owned(),
                "soon".to_owned(),
            ),
        ]),
        None,
        None,
    );
    assert_eq!(invalid.batch_size, 512);
    assert_eq!(invalid.flush_interval, Duration::from_secs(10));
    drop((tuned, invalid));
}

#[tokio::test]
async fn callback_logger_adaptive_throttle_samples_move_the_limit() {
    let logger = logger(
        ScriptedClient::with_replies(&[]),
        r#","s3_adaptive_concurrency":true,"s3_max_concurrent_uploads":2,"s3_max_adaptive_concurrency":4,"s3_max_queue_size":9,"s3_batch_file_upload":true"#,
        BTreeMap::new(),
        None,
        None,
    );
    assert_eq!(logger.settings.max_concurrent_uploads, 2);
    assert_eq!(logger.settings.max_queue_size, 9);
    assert!(logger.settings.batch_file_upload);
    assert_eq!(logger.uploads.snapshot().limit, 2);
    let throttle = logger
        .transport
        .throttle
        .as_ref()
        .expect("adaptive concurrency feeds the limiter");
    throttle.record(false);
    throttle.record(false);
    assert_eq!(logger.uploads.snapshot().limit, 3);
    drop(logger);
}

#[tokio::test]
async fn callback_logger_raises_the_adaptive_ceiling_to_the_window() {
    let logger = logger(
        ScriptedClient::with_replies(&[]),
        r#","s3_adaptive_concurrency":true,"s3_max_concurrent_uploads":3,"s3_max_adaptive_concurrency":2"#,
        BTreeMap::new(),
        None,
        None,
    );
    let throttle = logger
        .transport
        .throttle
        .as_ref()
        .expect("adaptive concurrency feeds the limiter");
    throttle.record(false);
    throttle.record(false);
    throttle.record(false);
    assert_eq!(logger.uploads.snapshot().limit, 3);
    drop(logger);
}

#[tokio::test]
async fn callback_logger_reuses_the_cold_storage_key_only_when_cold_storage_is_on() {
    let day_key = "2009-02-13/time-23-31-30-000000_s3-model-event.json";
    let text = PAYLOAD.replace(
        r#""metadata": {}"#,
        &format!(r#""metadata": {{"cold_storage_object_key": "{day_key}"}}"#),
    );
    let environment = BTreeMap::from([("S3_PARTITION_GRANULARITY".to_owned(), "hour".to_owned())]);
    let enabled = logger(
        ScriptedClient::with_replies(&[]),
        "",
        environment.clone(),
        Some("s3_v2"),
        None,
    );
    enabled
        .async_log_success_event(event(&text))
        .await
        .expect("the event is queued");
    assert_eq!(enabled.queue.snapshot().entries[0].s3_object_key, day_key);
    let disabled = logger(
        ScriptedClient::with_replies(&[]),
        "",
        environment,
        None,
        None,
    );
    disabled
        .async_log_success_event(event(&text))
        .await
        .expect("the event is queued");
    assert_eq!(
        disabled.queue.snapshot().entries[0].s3_object_key,
        "2009-02-13/23/time-23-31-30-000000_s3-model-event.json"
    );
    drop((enabled, disabled));
}

const COLD_KEY: &str = "2026-01-02/time-03-04-05-000000_req-1.json";

#[tokio::test]
async fn cold_storage_read_downloads_the_object_key() {
    let stored =
        r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"temperature":0.25}"#;
    let client = ScriptedClient::with_object(200, stored);
    let logger = logger(Arc::clone(&client), "", BTreeMap::new(), None, None);
    let found = logger
        .cold_storage_request(COLD_KEY)
        .await
        .expect("a cold storage read never fails");
    let expected: Fields = serde_json::from_str(stored).expect("the stored object parses");
    assert_eq!(found, Some(expected));
    assert_eq!(
        client.requests(),
        [format!("http://127.0.0.1:9000/logs/{COLD_KEY}")]
    );
    let methods: Vec<Method> = client
        .sent
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|request| request.method.clone())
        .collect();
    assert_eq!(methods, [Method::GET]);
    assert_eq!(
        client.header("x-amz-content-sha256").as_deref(),
        Some(EMPTY_SHA256)
    );
    let authorization = client.header("authorization").expect("the read is signed");
    assert!(authorization.contains("Credential=DEFAULTKEYID/"));
    drop(logger);
}

#[rstest]
#[case::not_found(404, r#"{"model":"gpt-4o"}"#)]
#[case::not_json(200, "not json")]
#[case::list(200, r#"[{"model":"gpt-4o"}]"#)]
#[tokio::test]
async fn cold_storage_read_answers_none(#[case] status: u16, #[case] body: &str) {
    let client = ScriptedClient::with_object(status, body);
    let logger = logger(Arc::clone(&client), "", BTreeMap::new(), None, None);
    let found = logger
        .cold_storage_request(COLD_KEY)
        .await
        .expect("a missing object is no error");
    assert_eq!(found, None);
    assert_eq!(client.requests().len(), 1);
    drop(logger);
}

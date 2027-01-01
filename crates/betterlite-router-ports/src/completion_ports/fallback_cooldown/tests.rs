#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::events::{LoggingEvent, has_run_logging};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::fallback_attempts::cooldown::FallbackCooldown as _;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router::routing_retries::attempt::ProviderFailure;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ports::{FallbackRuns as _, HookStamps};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, AttemptScope, FallbackRun, RetryFailure, RouterError, SyncAnswer,
    SyncAttempt,
};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use chrono::{DateTime, Utc};
use rstest::rstest;
use serde_json::Number;

use super::{FallbackCooldowns, LoggedFallbacks};
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::call_ports::pre_call::PreCallChecksAdapter;
use crate::completion_ports::error_classes::context;
use crate::completion_ports::errors::RETRY_SKIPPED;
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::support::{
    Absent, chat_request, completion, entry, fallbacks_adapter, parts, server_error, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::RouterCaches;

const PRIMARY: &str = "dep-primary";
const BACKUP: &str = "dep-backup";
const CHAIN: &str = r#"[{"chat":["backup"]}]"#;

fn logged_walks() -> LoggedFallbacks {
    configured_walks("", None)
}

fn configured_walks(settings: &str, policy: Option<Json>) -> LoggedFallbacks {
    let mut primary = entry("chat", PRIMARY, "openai/gpt-4o");
    primary.model_info.insert(
        "cooldown_time".to_owned(),
        Json::Number(Number::from(12_u32)),
    );
    let mut backup = entry("backup", BACKUP, "openai/gpt-4o-mini");
    if let Some(value) = policy {
        backup
            .model_info
            .insert("allowed_fails_policy".to_owned(), value);
    }
    let router = ProxyRouter::build(parts(vec![primary, backup])).unwrap();
    walks_over(router, settings)
}

fn walks_over(router: ProxyRouter, settings: &str) -> LoggedFallbacks {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "router_settings:\n  cooldown_time: 30\n  num_retries: 0\n{settings}"
    ))
    .unwrap();
    let caches = RouterCaches::new(&config, None, Arc::new(|| 0.0_f64)).unwrap();
    let mut walk = fallbacks_adapter(Arc::new(router));
    Arc::get_mut(&mut walk.config).unwrap().num_retries = 0;
    LoggedFallbacks {
        walk,
        service: caches.cooldowns,
        clock: || {
            DateTime::parse_from_rfc3339("2026-01-01T00:00:10Z")
                .unwrap()
                .with_timezone(&Utc)
        },
    }
}

fn handle(event: LoggingEvent, stream: bool) -> LoggingHandle {
    let mut init: LoggingInit = serde_json::from_str(
        r#"{"model":"chat","call_type":"acompletion","start_time":"2026-01-01T00:00:00Z","litellm_call_id":"fallback","function_id":"walk"}"#,
    ).unwrap();
    init.stream = Some(stream);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut state = LoggingState::new(
        init,
        setup,
        &redactor,
        || "trace".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    has_run_logging(&mut state, event);
    LoggingHandle {
        state: Arc::new(Mutex::new(state)),
        correlation: Arc::new(Mutex::new(correlation)),
        deferred: Arc::default(),
    }
}

fn provider(status: u16, id: Option<&str>, retry_after: Option<i64>) -> FallbackError {
    let details = ApiDetails {
        context: context(
            "provider failure".to_owned(),
            Some("backup"),
            Some("openai"),
        ),
        status,
    };
    FallbackError::Provider(Box::new(ProviderFailure {
        error: ErrorClass::Api(Box::new(details)),
        deployment_id: id.map(str::to_owned),
        deployment_num_retries: None,
        retry_after,
    }))
}

async fn failed(
    walks: &LoggedFallbacks,
    logging: Option<LoggingHandle>,
    request: &RequestMap,
    error: &FallbackError,
) {
    let cooldown = FallbackCooldowns { walks, logging };
    cooldown.failed_target(request, error).await;
}

fn assert_untouched(walks: &LoggedFallbacks) {
    let service = &walks.service;
    let ids = [PRIMARY.to_owned(), BACKUP.to_owned()];
    assert!(service.local_cooling_ids(&ids).unwrap().is_empty());
    assert_eq!(service.counters.failures_for_minute(PRIMARY), 0);
    assert_eq!(service.counters.failures_for_minute(BACKUP), 0);
}

#[rstest]
#[case::absent(None)]
#[case::only_sync(Some(handle(LoggingEvent::SyncFailure, false)))]
#[case::success(Some(handle(LoggingEvent::AsyncSuccess, false)))]
#[case::stream(Some(handle(LoggingEvent::AsyncFailure, true)))]
#[tokio::test]
async fn requires_a_logged_async_failure(#[case] logging: Option<LoggingHandle>) {
    let walks = logged_walks();
    let error = provider(401, Some(BACKUP), None);
    failed(&walks, logging, &chat_request("backup"), &error).await;
    assert_untouched(&walks);
}

#[rstest]
#[case::missing_id(provider(401, None, None))]
#[case::unknown_id(provider(401, Some("tenant-specific"), None))]
#[case::routing(FallbackError::Routing(Box::new(RoutingError::Cancelled)))]
#[tokio::test]
async fn ignores_metadata_when_the_error_has_no_known_id(#[case] error: FallbackError) {
    let walks = logged_walks();
    let logging = handle(LoggingEvent::AsyncFailure, false);
    let request = serde_json::from_str(r#"{"model":"backup","model_info":{"id":"dep-backup"},"metadata":{"model_info":{"id":"dep-primary"}}}"#).unwrap();
    failed(&walks, Some(logging), &request, &error).await;
    assert_untouched(&walks);
}

#[tokio::test]
async fn no_live_router_leaves_the_service_alone() {
    let mut walks = logged_walks();
    walks.walk.source = Arc::new(Absent);
    let logging = handle(LoggingEvent::AsyncFailure, false);
    let error = provider(401, Some(BACKUP), None);
    failed(&walks, Some(logging), &chat_request("backup"), &error).await;
    assert_untouched(&walks);
}

#[rstest]
#[case::generic_404(404, Some(text("retrieve")), false)]
#[case::false_is_present(404, Some(Json::Bool(false)), false)]
#[case::generic_401(401, Some(text("retrieve")), true)]
#[case::ordinary_404(404, None, true)]
#[case::null_404(404, Some(Json::Null), true)]
#[tokio::test]
async fn generic_guard_skips_only_request_scoped_not_found(
    #[case] status: u16,
    #[case] original: Option<Json>,
    #[case] cooled: bool,
) {
    let walks = logged_walks();
    let logging = handle(LoggingEvent::AsyncFailure, false);
    let mut request = chat_request("backup");
    if let Some(value) = original {
        request.insert("original_generic_function".to_owned(), value);
    }
    let error = provider(status, Some(BACKUP), None);
    failed(&walks, Some(logging), &request, &error).await;
    let ids = [BACKUP.to_owned()];
    assert_eq!(
        walks.service.counters.failures_for_minute(BACKUP),
        i64::from(cooled)
    );
    assert_eq!(
        walks.service.local_cooling_ids(&ids).unwrap().len(),
        usize::from(cooled)
    );
}

#[rstest]
#[case::exact_limit(Some("2026-01-01T00:00:05Z"), true, 0)]
#[case::early_provider_timeout(Some("2026-01-01T00:00:06Z"), true, 1)]
#[case::no_api_start(None, true, 0)]
#[case::router_limit(None, false, 1)]
#[tokio::test]
async fn timeout_uses_this_attempt_and_now_instead_of_the_previous_end(
    #[case] started: Option<&str>,
    #[case] client_side: bool,
    #[case] failures: i64,
) {
    let walks = logged_walks();
    let logging = handle(LoggingEvent::AsyncFailure, false);
    {
        let mut state = logging.state.lock().unwrap();
        let details = &mut state.model_call_details;
        let params = RequestMap::from([
            ("client_side_timeout".to_owned(), Json::Bool(client_side)),
            ("timeout".to_owned(), Json::Number(Number::from(5_u32))),
        ]);
        details.insert("litellm_params".to_owned(), Json::Object(params));
        details.insert("end_time".to_owned(), text("2026-01-01T00:00:01Z"));
        if let Some(value) = started {
            details.insert("api_call_start_time".to_owned(), text(value));
        }
    }
    let error = provider(408, Some(BACKUP), None);
    failed(&walks, Some(logging), &chat_request("backup"), &error).await;
    assert_eq!(walks.service.counters.failures_for_minute(BACKUP), failures);
    assert!(
        walks
            .service
            .local_cooling_ids(&[BACKUP.to_owned()])
            .unwrap()
            .is_empty()
    );
}

#[rstest]
#[case::router(BACKUP, None, Some(Seconds(30.0_f64)))]
#[case::negative(BACKUP, Some(-1), Some(Seconds(30.0_f64)))]
#[case::header(BACKUP, Some(7), Some(Seconds(7.0_f64)))]
#[case::zero(BACKUP, Some(0), None)]
#[case::deployment(PRIMARY, Some(7), Some(Seconds(12.0_f64)))]
#[tokio::test]
async fn cools_only_the_error_id_with_deployment_header_router_precedence(
    #[case] id: &str,
    #[case] header: Option<i64>,
    #[case] expected: Option<Seconds>,
) {
    let walks = logged_walks();
    let logging = handle(LoggingEvent::AsyncFailure, false);
    let request =
        serde_json::from_str(r#"{"model":"chat","metadata":{"model_info":{"id":"dep-primary"}}}"#)
            .unwrap();
    let error = provider(401, Some(id), header);
    failed(&walks, Some(logging), &request, &error).await;
    let other = if id == PRIMARY { BACKUP } else { PRIMARY };
    let service = &walks.service;
    assert_eq!(service.counters.failures_for_minute(id), 1);
    assert_eq!(service.counters.failures_for_minute(other), 0);
    let records = service
        .cooldowns
        .local_records(&[id.to_owned(), other.to_owned()])
        .unwrap();
    assert!(records[1].is_none());
    assert_eq!(
        records[0]
            .as_ref()
            .map(|record| Seconds(record.cooldown_time)),
        expected
    );
    if let Some(record) = &records[0] {
        assert_eq!(record.status_code, "401");
        assert_eq!(record.exception_received, "provider failure");
    }
}

async fn assert_class_cooldown(walks: &LoggedFallbacks, error: ErrorClass, cooled: bool) {
    let logging = handle(LoggingEvent::AsyncFailure, false);
    let failure = FallbackError::Provider(Box::new(ProviderFailure {
        error,
        deployment_id: Some(BACKUP.to_owned()),
        deployment_num_retries: None,
        retry_after: None,
    }));
    failed(walks, Some(logging), &chat_request("backup"), &failure).await;
    assert_eq!(walks.service.counters.failures_for_minute(BACKUP), 1);
    let cooling = walks
        .service
        .local_cooling_ids(&[BACKUP.to_owned()])
        .unwrap();
    assert_eq!(cooling.len(), usize::from(cooled));
}

#[rstest]
#[case::connection_wrapper(ErrorClass::Api(Box::new(ApiDetails {
    context: context("wrapped APIConnectionError".to_owned(), None, None),
    status: 401,
})), false)]
#[case::no_status(ErrorClass::Unclassified(Box::new(context("unknown".to_owned(), None, None))), false)]
#[case::server_error(server_error(), true)]
#[tokio::test]
async fn only_a_real_server_status_cools_at_zero_allowed_fails(
    #[case] error: ErrorClass,
    #[case] cooled: bool,
) {
    let walks = configured_walks("  allowed_fails: 0", None);
    assert_class_cooldown(&walks, error, cooled).await;
}

#[rstest]
#[case::ordinary(None, false)]
#[case::explicit(Some(serde_json::from_str(r#"{"BadRequestErrorAllowedFails":0}"#).unwrap()), true)]
#[tokio::test]
async fn typed_bad_request_obeys_the_deployment_policy(
    #[case] policy: Option<Json>,
    #[case] cooled: bool,
) {
    let walks = configured_walks("", policy);
    let details = context("bad input".to_owned(), None, None);
    let error = ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::from(details)));
    assert_class_cooldown(&walks, error, cooled).await;
}

struct FailingAttempt(LoggingHandle);

impl FailingAttempt {
    fn failure(request: &RequestMap) -> RouterError {
        let backup = request.get("model") == Some(&text("backup"));
        let mut error = if backup {
            let details = ApiDetails {
                context: context("invalid key".to_owned(), None, None),
                status: 401,
            };
            RouterError::from(ErrorClass::Api(Box::new(details)))
        } else {
            RouterError::from(server_error())
        };
        error.failed_deployment_id = Some(if backup { BACKUP } else { PRIMARY }.to_owned());
        error
    }
}

#[async_trait]
impl AsyncAttempt for FailingAttempt {
    fn logging(&self) -> Option<&LoggingHandle> {
        Some(&self.0)
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(Self::failure(&request))
    }
}

#[async_trait]
impl SyncAttempt for FailingAttempt {
    fn logging(&self) -> Option<&LoggingHandle> {
        Some(&self.0)
    }

    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        Err(Self::failure(&request))
    }
}

#[rstest]
#[case::asynchronous(false)]
#[case::blocking(true)]
#[tokio::test]
async fn both_walks_cool_the_target_but_keep_the_original_error(#[case] blocking: bool) {
    let walks = logged_walks();
    let router = walks.walk.source.current().unwrap();
    install_applied(&router, &[("fallbacks", CHAIN)]);
    let fallbacks = walks.router_chains().fallbacks.unwrap();
    let attempt = Arc::new(FailingAttempt(handle(LoggingEvent::AsyncFailure, false)));
    let mut request = chat_request("chat");
    walks.update("chat", &mut request).unwrap();
    let run = Box::new(FallbackRun {
        request,
        fallbacks,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    });
    let error = if blocking {
        walks.run_sync(run, attempt).await.err().unwrap()
    } else {
        walks.run(run, attempt).await.err().unwrap()
    };
    assert_eq!(error.failed_deployment_id.as_deref(), Some(PRIMARY));
    assert_eq!(error.class.metadata().status_code, 500);
    assert_eq!(walks.service.counters.failures_for_minute(BACKUP), 1);
    let ids = [PRIMARY.to_owned(), BACKUP.to_owned()];
    assert_eq!(walks.service.local_cooling_ids(&ids).unwrap(), [BACKUP]);
}

#[test]
fn forwards_live_timeouts_and_a_missing_router() {
    let mut walks = logged_walks();
    let router = walks.walk.source.current().unwrap();
    install_applied(&router, &[("timeout", "11")]);
    assert_eq!(
        walks.router_timeouts().timeout.to_bits(),
        11.0_f64.to_bits()
    );
    walks.walk.source = Arc::new(Absent);
    assert!(walks.update("chat", &mut chat_request("chat")).is_err());
}

struct Embeddings {
    seen: Mutex<Vec<String>>,
    failed_id: Option<&'static str>,
}

#[async_trait]
impl GenericCallExecutor for Embeddings {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let id = model_info_id(&request.args).unwrap();
        self.seen.lock().unwrap().push(id.to_owned());
        let logging = request.logging.unwrap();
        if id == PRIMARY {
            has_run_logging(
                &mut logging.state.lock().unwrap(),
                LoggingEvent::AsyncFailure,
            );
            return Err(GenericError::from(server_error()));
        }
        let details = ApiDetails {
            context: context("invalid key".to_owned(), None, None),
            status: 401,
        };
        let mut error = GenericError::from(ErrorClass::Api(Box::new(details)));
        if let GenericError::Failed(failure) = &mut error {
            failure.failed_deployment_id = self.failed_id.map(str::to_owned);
        }
        Err(error)
    }
}

fn embedding_router(
    walks: &Arc<LoggedFallbacks>,
    executor: Arc<Embeddings>,
    chain: &str,
) -> RouterSingleCalls {
    let source = &walks.walk.source;
    let router = source.current().unwrap();
    install_applied(&router, &[("fallbacks", chain)]);
    let gateway = completion(
        router,
        Arc::default(),
        Arc::<LoggedFallbacks>::clone(walks),
        Arc::new(UnmanagedPrompts),
    );
    let blocking = BlockingFallbacksAdapter {
        source: Arc::clone(source),
        config: Arc::clone(&walks.walk.config),
    };
    let checks = PreCallChecksAdapter {
        source: Arc::clone(source),
        config: Arc::default(),
    };
    RouterSingleCalls::new(
        gateway,
        Arc::new(blocking),
        Arc::new(checks),
        vec![("aembedding".to_owned(), executor)],
    )
    .unwrap()
}

async fn embedding_attempts(
    walks: &Arc<LoggedFallbacks>,
    chain: &str,
    failed_id: Option<&'static str>,
) -> Vec<String> {
    let executor = Arc::new(Embeddings {
        seen: Mutex::default(),
        failed_id,
    });
    let calls = embedding_router(walks, Arc::clone(&executor), chain);
    let scope = AttemptScope {
        logging: Some(handle(LoggingEvent::SyncFailure, false)),
        caller: None,
    };
    let call = AsyncCall::Embedding(text("input"));
    let error = calls
        .async_call("chat", call, RequestMap::new(), &scope)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class().metadata().status_code, 500);
    let GenericError::Failed(failure) = error else {
        panic!("the embedding executor returned a provider error");
    };
    assert_eq!(failure.failed_deployment_id, None);
    executor.seen.lock().unwrap().clone()
}

#[rstest]
#[case::retry_skip_only(None, 0, 0)]
#[case::server_stamp(Some(BACKUP), 0, 1)]
#[case::distinct_ids(Some(PRIMARY), 1, 0)]
#[tokio::test]
async fn logged_embedding_fallback_keeps_the_retry_skip_id_out_of_cooldown(
    #[case] failed_id: Option<&'static str>,
    #[case] primary_count: i64,
    #[case] backup_count: i64,
) {
    let walks = Arc::new(logged_walks());
    let seen = embedding_attempts(&walks, CHAIN, failed_id).await;
    assert_eq!(seen, [PRIMARY, BACKUP]);
    let ids = [PRIMARY.to_owned(), BACKUP.to_owned()];
    let cooling = walks.service.local_cooling_ids(&ids).unwrap();
    assert_eq!(cooling, failed_id.as_slice());
    let counters = &walks.service.counters;
    assert_eq!(counters.failures_for_minute(PRIMARY), primary_count);
    assert_eq!(counters.failures_for_minute(BACKUP), backup_count);
}

#[tokio::test]
async fn embedding_retry_excludes_the_pick_but_cools_only_the_provider_stamp() {
    let primary = entry("chat", PRIMARY, "openai/gpt-4o");
    let mut backup = entry("backup", BACKUP, "openai/gpt-4o-mini");
    // Simple shuffle can pick the unweighted spare only after the retry excludes the backup.
    backup
        .litellm_params
        .insert("weight".to_owned(), Json::Number(Number::from(1_u32)));
    let spare = entry("backup", "dep-spare", "openai/gpt-4.1");
    let router = ProxyRouter::build(parts(vec![primary, backup, spare])).unwrap();
    let walks = Arc::new(walks_over(router, ""));
    let chain = r#"[{"chat":[{"model":"backup","num_retries":1}]}]"#;
    let seen = embedding_attempts(&walks, chain, Some(PRIMARY)).await;
    assert_eq!(seen, [PRIMARY, BACKUP, "dep-spare"]);
    let ids = [PRIMARY, BACKUP, "dep-spare"].map(str::to_owned);
    let service = &walks.service;
    assert_eq!(service.local_cooling_ids(&ids).unwrap(), [PRIMARY]);
    assert_eq!(service.counters.failures_for_minute(PRIMARY), 1);
    assert_eq!(service.counters.failures_for_minute(BACKUP), 0);
    assert_eq!(service.counters.failures_for_minute("dep-spare"), 0);
}

struct RetryOnly(Mutex<Vec<Option<Json>>>);

#[async_trait]
impl AsyncAttempt for RetryOnly {
    async fn call(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("the retry walk needs both IDs"))
    }

    async fn call_for_retry(&self, request: RequestMap) -> Result<AsyncAnswer, RetryFailure> {
        let skipped = request.get(RETRY_SKIPPED).cloned();
        self.0.lock().unwrap().push(skipped);
        let details = ApiDetails {
            context: context("invalid key".to_owned(), None, None),
            status: 401,
        };
        Err(RetryFailure {
            error: Box::new(RouterError::from(ErrorClass::Api(Box::new(details)))),
            retry_skip_deployment_id: Some(PRIMARY.to_owned()),
            pre_routing: HookStamps::default(),
        })
    }
}

#[tokio::test]
async fn retry_only_identity_still_excludes_the_deployment_on_the_next_attempt() {
    let mut walks = logged_walks();
    Arc::get_mut(&mut walks.walk.config).unwrap().num_retries = 1;
    let attempt = Arc::new(RetryOnly(Mutex::default()));
    let run = FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    };
    let port = Arc::clone(&attempt);
    let error = walks.run(Box::new(run), port).await.err().unwrap();
    assert_eq!(error.failed_deployment_id, None);
    let excluded = Json::List(vec![text(PRIMARY)]);
    assert_eq!(*attempt.0.lock().unwrap(), [None, Some(excluded)]);
}

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::vec::IntoIter;

use async_trait::async_trait;
use axum::extract::FromRequestParts as _;
use axum::http::Request;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as ProviderRequest;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::logging_failure::FailureClock;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::failed_call::CallWindow;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router_ports::completion_ports::fallback_cooldown::LoggedFallbacks;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use chrono::{DateTime, FixedOffset};
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::MutexGuard;
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;
use tracing::instrument::WithSubscriber as _;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

use super::cooldown_selection::cooldown_state;
use super::{
    ANSWER_JSON, AsyncAnswer, Inputs, RouterStream, chunk_content, json, json_request, model_of,
    object_fields, proxy_seam, router_completion,
};
use crate::api::request_intake::{self, IntakeCaller};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::targets::Attempt;
use crate::app::inference::router_completion::assemble_completion;
use crate::app::inference::router_completion::chat_target::LoggedTarget;
use crate::app::inference::router_completion::chat_target::tests::target as logged_target;
use crate::app::inference::router_completion::identity::TLS_INITIALIZATION;
use crate::server::chat_setup::vertex_embedding::vertex_chat_runtime;
use crate::state::ServerState;

const SERVER_ERROR: &str = r#"{"error":{"message":"failed","type":"server_error"}}"#;
const BAD_KEY: &str = r#"{"error":{"message":"invalid key","type":"invalid_request_error","code":"invalid_api_key"}}"#;
const REJECTED: &str = r#"{"error":{"message":"{\"detail\":[{\"loc\":[\"body\",\"temperature\"],\"msg\":\"extra inputs are not permitted\"}]}","type":"invalid_request_error","param":"temperature","code":"invalid_request_error"}}"#;
const PROVIDER_TIMEOUT: &str = r#"{"error":{"message":"provider timeout","type":"timeout"}}"#;
const PRIMARY: &str = r#"{"model":"primary","messages":[{"role":"user","content":"hi"}]}"#;
const BACKUP: &str = r#"{"model":"backup","messages":[{"role":"user","content":"hi"}]}"#;
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

fn config(address: SocketAddr) -> String {
    let backup = format!("api_base: 'http://{address}/v1'");
    config_with_backup(address, &backup, "backup")
}

fn config_with_backup(address: SocketAddr, backup: &str, target: &str) -> String {
    let params = format!("{backup}, api_key: backup-key");
    groups_with_backup(address, "openai/gpt-4o-mini", &params, target)
}

fn groups_with_backup(address: SocketAddr, model: &str, params: &str, target: &str) -> String {
    format!(
        "model_list:
  - model_name: primary
    model_info: {{id: dep-primary}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: primary-key}}
  - model_name: backup
    model_info: {{id: dep-backup}}
    litellm_params: {{model: '{model}', {params}}}
router_settings:
  num_retries: 0
  cooldown_time: 30.0
  fallbacks: [{{primary: [{target}]}}]
"
    )
}

#[tokio::test]
async fn fallback_cooldown_counts_the_failed_backup_once_and_blocks_the_next_pick() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("401 Unauthorized", &HEADERS, BAD_KEY),
    ])
    .unwrap();
    let state = cooldown_state(&config(upstream.address));
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let error = completion
        .acompletion(json_request(PRIMARY), Some(&handle), None)
        .await
        .err()
        .unwrap();
    let requests = upstream.finish().unwrap();
    assert_eq!(model_of(&json_request(&requests[0].body)), "gpt-4o");
    assert_eq!(model_of(&json_request(&requests[1].body)), "gpt-4o-mini");
    assert_eq!(error.class.metadata().status_code, 500);
    assert_eq!(error.failed_deployment_id.as_deref(), Some("dep-primary"));
    assert!(!should_run_logging(
        &handle.state.lock().unwrap(),
        LoggingEvent::AsyncFailure
    ));
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = [String::from("dep-backup")];
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 1);
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
    let blocked = completion
        .acompletion(json_request(BACKUP), None, None)
        .await
        .err()
        .unwrap();
    let facts = blocked.no_deployment.unwrap();
    assert_eq!(facts.error_type, "all_deployments_in_cooldown");
    assert_eq!(facts.cooldown_time.to_bits(), 30.0_f64.to_bits());
}

fn assert_override(state: &ServerState, handle: &LoggingHandle, group: &str) {
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let backup = &catalog.models[catalog.id_index["dep-backup"]];
    let mut params = backup.litellm_params.clone();
    params.insert("api_key".to_owned(), json(r#""invalid-override""#));
    let expected = generate_model_id(group, &params);
    let logged = handle.state.lock().unwrap();
    let info = object_fields(&logged.litellm_params["model_info"]);
    assert_eq!(info["original_model_id"], json(r#""dep-backup""#));
    assert_eq!(info["id"], Json::Text(expected));
    let metadata = object_fields(&logged.litellm_params["metadata"]);
    assert_eq!(metadata["model_group"], Json::Text(group.to_owned()));
    assert_eq!(metadata["deployment_model_name"], json(r#""backup""#));
    assert_eq!(metadata["model_info"], logged.litellm_params["model_info"]);
}

#[rstest]
#[case::configured("backup", ", api_key: backup-key", "backup-key")]
#[case::aliased("standby", ", api_key: backup-key", "backup-key")]
#[case::provider_default("standby", "", "deployment-key")]
#[tokio::test]
async fn fallback_cooldown_rejected_override_leaves_the_configured_backup_available(
    #[case] group: &str,
    #[case] key_setting: &str,
    #[case] expected_key: &str,
) {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("401 Unauthorized", &HEADERS, BAD_KEY),
        reply("200 OK", &HEADERS, ANSWER_JSON),
    ])
    .unwrap();
    let target = format!("{{model: {group}, api_key: invalid-override}}");
    let backup = format!("api_base: 'http://{}/v1'{key_setting}", upstream.address);
    let groups = groups_with_backup(upstream.address, "openai/gpt-4o-mini", &backup, &target);
    let source = format!("{groups}  model_group_alias: {{standby: backup}}\n");
    let state = cooldown_state(&source);
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let mut request = json_request(PRIMARY);
    let literal = json(r#""os.environ/UNSET""#);
    request.insert("user".to_owned(), literal.clone());
    let error = completion
        .acompletion(request, Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    assert_override(&state, &handle, group);
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 0);
    completion
        .acompletion(json_request(BACKUP), None, None)
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert!(sent[1].head.contains("Bearer invalid-override"));
    assert_eq!(json_request(&sent[1].body)["user"], literal);
    assert!(sent[2].head.contains(&format!("Bearer {expected_key}")));
}

async fn backup_accepts_request(listener: TcpListener) -> bool {
    let identity = generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let (socket, _peer) = listener.accept().await.unwrap();
    let Ok(stream) = TlsAcceptor::from(Arc::new(tls)).accept(socket).await else {
        return false;
    };
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await.unwrap();
    assert!(line.starts_with("POST /v1/chat/completions "));
    true
}

#[rstest]
#[case::requires_verification(true)]
#[case::allows_self_signed(false)]
#[tokio::test]
async fn fallback_cooldown_override_uses_the_backup_tls_policy(#[case] verify: bool) {
    let primary = serve_each(vec![reply(
        "500 Internal Server Error",
        &HEADERS,
        SERVER_ERROR,
    )])
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let backup = format!("api_base: 'https://{address}/v1', ssl_verify: {verify}");
    let target = "{model: backup, api_key: invalid-override}";
    let groups = config_with_backup(primary.address, &backup, target);
    let source = format!("{groups}litellm_settings: {{ssl_verify: {}}}\n", !verify);
    let state = cooldown_state(&source);
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let call = completion.acompletion(json_request(PRIMARY), Some(&handle), None);
    let (accepted, answer) = tokio::join!(
        timeout(Duration::from_secs(10), backup_accepts_request(listener)),
        call
    );
    assert_eq!(accepted.unwrap(), !verify);
    assert_eq!(answer.err().unwrap().class.metadata().status_code, 500);
    assert_eq!(primary.finish().unwrap().len(), 1);
    assert_override(&state, &handle, "backup");
}

const PRIMARY_API: i64 = 1_800_000_000;
const BACKUP_START: i64 = PRIMARY_API + 2;
const BACKUP_API: i64 = BACKUP_START + 80;
const EARLY_TIMEOUT: i64 = BACKUP_API + 30;
const DEADLINE: i64 = BACKUP_API + 100;

struct TimedAttempts {
    inner: LoggedTarget,
    clock: Arc<dyn FailureClock>,
    starts: Mutex<Vec<i64>>,
    retried: AtomicBool,
}

struct AttemptClock {
    times: Mutex<IntoIter<i64>>,
    handle: LoggingHandle,
    preparation: Preparation,
}

enum Preparation {
    Ready(&'static str),
    Azure(Arc<RecordingReader>),
    Text(Arc<AtomicBool>),
    Transport(TaskTracker),
}

impl Preparation {
    fn finished(&self) -> bool {
        match self {
            Self::Ready(_) => true,
            Self::Azure(reader) => reader
                .reads
                .lock()
                .unwrap()
                .iter()
                .any(|name| name == "AZURE_OPENAI_API_KEY"),
            Self::Text(transformed) => transformed.load(Ordering::SeqCst),
            // Only a fully prepared request holds the backup client's HTTP lease.
            Self::Transport(leases) => !leases.is_empty(),
        }
    }
}

impl FailureClock for AttemptClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let mut seconds = self.times.lock().unwrap().next().unwrap();
        let expected = if seconds == PRIMARY_API {
            Some("openai")
        } else if let Preparation::Ready(provider) = self.preparation {
            Some(provider)
        } else {
            None
        };
        if let Some(provider) = expected {
            let prepared = self.handle.state.try_lock().unwrap();
            assert_eq!(prepared.custom_llm_provider.as_deref(), Some(provider));
        }
        // The simulated 80 seconds elapse only when the provider has finished preparation.
        if seconds == BACKUP_API && !self.preparation.finished() {
            seconds = BACKUP_START;
        }
        DateTime::from_timestamp(seconds, 0).unwrap().fixed_offset()
    }
}

fn timed_attempts(
    state: &ServerState,
    handle: &LoggingHandle,
    backup: &[i64],
    preparation: Preparation,
) -> TimedAttempts {
    let mut times = vec![PRIMARY_API];
    times.extend_from_slice(backup);
    TimedAttempts {
        inner: logged_target(state),
        clock: Arc::new(AttemptClock {
            times: Mutex::new(times.into_iter()),
            handle: handle.clone(),
            preparation,
        }),
        starts: Mutex::default(),
        retried: AtomicBool::new(false),
    }
}

#[async_trait]
impl CallTarget for TimedAttempts {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let handle = logging.unwrap();
        let answer = self
            .inner
            .logged_attempt(request, handle, Attempt::Call, Arc::clone(&self.clock))
            .await;
        let state = handle.state.lock().unwrap();
        assert!(state.model_call_details.contains_key("api_call_start_time"));
        let window = CallWindow::from_logging(&state, None);
        let mut starts = self.starts.lock().unwrap();
        let status = if starts.is_empty() { 500_u16 } else { 408_u16 };
        assert_eq!(
            answer.as_ref().unwrap_err().class.metadata().status_code,
            status
        );
        starts.push(window.started.unwrap().timestamp());
        answer
    }

    async fn retry(
        &self,
        _request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.retried.store(true, Ordering::SeqCst);
        Err(CallError::from(plain_error(
            "this fallback walk disables retries",
        )))
    }
}

fn timed_router(
    state: &Arc<ServerState>,
    attempts: Arc<TimedAttempts>,
    elapsed: bool,
) -> RouterCompletion {
    let seam = proxy_seam(state).unwrap();
    let mut router = assemble_completion(state, &seam)
        .unwrap()
        .assembled
        .completion;
    let mut ports = Arc::into_inner(router.parts).unwrap();
    ports.async_target = attempts;
    let inputs = Inputs::load(state, &seam).unwrap();
    let walk = FallbacksAdapter {
        source: seam.router,
        config: Arc::new(inputs.fallbacks_config(state, seam.config)),
    };
    ports.fallbacks = Arc::new(LoggedFallbacks {
        walk,
        service: Arc::clone(&seam.runtime.unwrap().cooldowns),
        clock: if elapsed {
            || DateTime::from_timestamp(DEADLINE, 0).unwrap()
        } else {
            || DateTime::from_timestamp(EARLY_TIMEOUT, 0).unwrap()
        },
    });
    router.parts = Arc::new(ports);
    router
}

async fn intake_request(state: &ServerState, header: Option<&str>) -> RequestMap {
    let mut builder = Request::post("/v1/chat/completions");
    if let Some(value) = header {
        builder = builder.header("x-litellm-timeout", value);
    }
    let (mut parts, ()) = builder.body(()).unwrap().into_parts();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let mut body = json_request(PRIMARY);
    // Intake strips a caller's attempt to set this internal flag directly.
    body.insert("client_side_timeout".to_owned(), Json::Bool(true));
    let intake = request_intake::run(state, &caller, &serde_json::to_vec(&body).unwrap()).unwrap();
    assert_eq!(intake.backend.client_side_timeout, header.is_some());
    intake.data
}

async fn stall_backup(
    handle: &LoggingHandle,
    guard: MutexGuard<'_, ()>,
    listener: TcpListener,
) -> (Instant, BufReader<TcpStream>) {
    loop {
        let selected = {
            let state = handle.state.lock().unwrap();
            model_info_id(&state.litellm_params) == Some("dep-backup")
        };
        if selected {
            break;
        }
        sleep(Duration::from_millis(5)).await;
    }
    sleep(Duration::from_millis(400)).await;
    drop(guard);
    let released = Instant::now();
    let (socket, _peer) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("POST /v1/chat/completions "));
    // Keep the socket open without answering until the provider transport expires.
    (released, reader)
}

#[tokio::test]
async fn fallback_cooldown_tls_setup_leaves_the_full_caller_timeout_for_transport() {
    let primary = serve_each(vec![reply(
        "500 Internal Server Error",
        &HEADERS,
        SERVER_ERROR,
    )])
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let backup = format!("api_base: 'http://{address}/v1', ssl_verify: true");
    let target = "{model: backup, ssl_verify: false}";
    let groups = config_with_backup(primary.address, &backup, target);
    let state = cooldown_state(&format!("{groups}  allowed_fails: 0\n  timeout: 10\n"));
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let request = intake_request(&state, Some("1")).await;
    let guard = TLS_INITIALIZATION.lock().await;
    let delayed = stall_backup(&handle, guard, listener);
    let call = completion.acompletion(request, Some(&handle), None);
    let (result, observed) = tokio::join!(call, timeout(Duration::from_secs(5), delayed));
    let (released, _connection) = observed.unwrap();
    assert_eq!(result.err().unwrap().class.metadata().status_code, 500);
    assert_eq!(primary.finish().unwrap().len(), 1);
    assert!(released.elapsed() >= Duration::from_secs(1));
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 0);
    let ids = [String::from("dep-backup")];
    assert!(
        runtime
            .cooldowns
            .local_cooling_ids(&ids)
            .unwrap()
            .is_empty()
    );
}

fn assert_deadline(handle: &LoggingHandle, header: bool, attempts: &TimedAttempts, backup: i64) {
    let logged = handle.state.lock().unwrap();
    assert_eq!(
        logged.litellm_params["client_side_timeout"],
        Json::Bool(header)
    );
    let limit = if header { "100.0" } else { "50.0" };
    assert_eq!(logged.litellm_params["timeout"], json(limit));
    assert_eq!(*attempts.starts.lock().unwrap(), [PRIMARY_API, backup]);
    assert!(!attempts.retried.load(Ordering::SeqCst));
}

#[rstest]
#[case::caller_deadline(Some("100"), true, 0)]
#[case::early_provider_timeout_after_slow_preparation(Some("100"), false, 1)]
#[case::router_deadline(None, true, 1)]
#[tokio::test]
async fn fallback_cooldown_distinguishes_the_callers_deadline_from_a_provider_408(
    #[case] header: Option<&str>,
    #[case] elapsed: bool,
    #[case] expected: i64,
) {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("408 Request Timeout", &HEADERS, PROVIDER_TIMEOUT),
    ])
    .unwrap();
    let source = format!(
        "{}  allowed_fails: 0\n  timeout: 50\n",
        config(upstream.address)
    );
    let state = cooldown_state(&source);
    let handle = logging(0.0_f64);
    let attempts = Arc::new(timed_attempts(
        &state,
        &handle,
        &[BACKUP_API],
        Preparation::Ready("openai"),
    ));
    let completion = timed_router(&state, Arc::clone(&attempts), elapsed);
    let request = intake_request(&state, header).await;
    let error = completion
        .acompletion(request, Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    let sent = upstream.finish().unwrap();
    assert_eq!(model_of(&json_request(&sent[1].body)), "gpt-4o-mini");
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), expected);
    let ids = [String::from("dep-backup")];
    let cooling = runtime.cooldowns.local_cooling_ids(&ids).unwrap();
    assert_eq!(cooling.is_empty(), expected == 0);
    assert_deadline(&handle, header.is_some(), &attempts, BACKUP_API);
}

fn drop_params_state(address: SocketAddr, model: &str) -> Arc<ServerState> {
    let params = format!("api_base: 'http://{address}/v1', api_key: backup-key");
    let groups = groups_with_backup(address, model, &params, "backup");
    let source = format!("{groups}  allowed_fails: 0\nlitellm_settings: {{drop_params: true}}\n");
    cooldown_state(&source)
}

async fn repaired_timeout(
    provider: &'static str,
    rejection: &str,
) -> (Arc<ServerState>, LoggingHandle, Arc<TimedAttempts>) {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("422 Unprocessable Entity", &HEADERS, rejection),
        reply("408 Request Timeout", &HEADERS, PROVIDER_TIMEOUT),
    ])
    .unwrap();
    let model = format!("{provider}/gpt-4o-mini");
    let state = drop_params_state(upstream.address, &model);
    let handle = logging(0.0_f64);
    // The 422 takes 80 seconds and the resend takes 30, each inside the caller's 100 seconds.
    let attempts = Arc::new(timed_attempts(
        &state,
        &handle,
        &[BACKUP_START, BACKUP_API],
        Preparation::Ready(provider),
    ));
    let completion = timed_router(&state, Arc::clone(&attempts), false);
    let mut request = intake_request(&state, Some("100")).await;
    request.insert("temperature".to_owned(), json("0.5"));
    let error = completion
        .acompletion(request, Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    let sent = upstream.finish().unwrap();
    let initial = json_request(&sent[1].body);
    let resent = json_request(&sent[2].body);
    assert_eq!(model_of(&initial), "gpt-4o-mini");
    assert_eq!(model_of(&resent), "gpt-4o-mini");
    assert_eq!(initial["temperature"], json("0.5"));
    assert!(!resent.contains_key("temperature"));
    (state, handle, attempts)
}

#[tokio::test]
async fn fallback_cooldown_transformed_resend_gets_its_own_timeout_window() {
    let (state, handle, attempts) = repaired_timeout("openai", REJECTED).await;
    assert_deadline(&handle, true, &attempts, BACKUP_API);
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 1);
    let ids = [String::from("dep-backup")];
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
}

#[tokio::test]
async fn fallback_cooldown_foundry_repair_shares_the_original_timeout_window() {
    let (state, handle, attempts) = repaired_timeout("azure_ai", FOUNDRY_REJECTED).await;
    assert_deadline(&handle, true, &attempts, BACKUP_START);
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 0);
    let ids = [String::from("dep-backup")];
    assert!(
        runtime
            .cooldowns
            .local_cooling_ids(&ids)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn fallback_cooldown_preparation_failure_has_no_api_start() {
    let upstream = serve_each(vec![reply(
        "500 Internal Server Error",
        &HEADERS,
        SERVER_ERROR,
    )])
    .unwrap();
    let target = r#"{model: backup, api_key: "invalid\nheader"}"#;
    let backup = "api_base: 'http://127.0.0.1:1/v1'";
    let state = cooldown_state(&config_with_backup(upstream.address, backup, target));
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let error = completion
        .acompletion(json_request(PRIMARY), Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    assert_eq!(upstream.finish().unwrap().len(), 1);
    let logged = handle.state.lock().unwrap();
    let info = object_fields(&logged.litellm_params["model_info"]);
    assert_eq!(info["original_model_id"], json(r#""dep-backup""#));
    assert_eq!(logged.custom_llm_provider.as_deref(), Some("openai"));
    assert!(
        !logged
            .model_call_details
            .contains_key("api_call_start_time")
    );
}

fn first_choice(body: &Json) -> Option<&RequestMap> {
    let Json::List(choices) = object_fields(body).get("choices")? else {
        return None;
    };
    choices.first().map(object_fields)
}

async fn assert_stream(mut stream: Box<dyn RouterStream>) {
    let mut content = String::new();
    let mut reasons = Vec::new();
    while let Some(chunk) = stream.next_chunk().await.unwrap() {
        if let Some(part) = chunk_content(&chunk) {
            content.push_str(&part);
        }
        if let Some(Json::Text(reason)) =
            first_choice(&chunk).and_then(|choice| choice.get("finish_reason"))
        {
            reasons.push(reason.clone());
        }
    }
    stream.close().await;
    assert_eq!(content, "hi");
    assert_eq!(reasons, ["stop"]);
}

async fn check_success(state: &Arc<ServerState>, streamed: bool, mut request: RequestMap) {
    let completion = router_completion(state).unwrap().completion;
    let handle = logging(0.0_f64);
    handle.state.lock().unwrap().stream = Some(streamed);
    request.insert("stream".to_owned(), Json::Bool(streamed));
    let result = completion
        .acompletion(request, Some(&handle), None)
        .await
        .unwrap();
    match result {
        AsyncAnswer::Response(body) => {
            assert!(!streamed);
            let choice = first_choice(&body).unwrap();
            let message = object_fields(&choice["message"]);
            assert_eq!(message["role"], json(r#""assistant""#));
            assert_eq!(message["content"], json(r#""hello""#));
            assert_eq!(choice["finish_reason"], json(r#""stop""#));
        }
        AsyncAnswer::Stream(stream) => {
            assert!(streamed);
            assert_stream(stream).await;
        }
    }
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 0);
}

const FOUNDRY_REJECTED: &str = r#"{"error":{"message":"Extra parameters ['temperature'] are not allowed. Set extra-parameters to 'pass-through'","type":"invalid_request_error"}}"#;

#[rstest]
#[case::buffered(false, "openai/gpt-4o-mini", REJECTED)]
#[case::streamed(true, "openai/gpt-4o-mini", REJECTED)]
#[case::foundry(false, "azure_ai/gpt-4o-mini", FOUNDRY_REJECTED)]
#[tokio::test]
async fn fallback_cooldown_returns_the_successful_resend(
    #[case] stream: bool,
    #[case] model: &str,
    #[case] rejection: &str,
) {
    let success = if stream {
        let events = concat!(
            r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#,
            "\n\n",
            r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "\n\ndata: [DONE]\n\n"
        );
        reply("200 OK", &[("content-type", "text/event-stream")], events)
    } else {
        reply("200 OK", &HEADERS, ANSWER_JSON)
    };
    let upstream = serve_each(vec![
        reply("422 Unprocessable Entity", &HEADERS, rejection),
        success,
    ])
    .unwrap();
    let state = drop_params_state(upstream.address, model);
    let mut request = json_request(BACKUP);
    request.insert("temperature".to_owned(), json("0.5"));
    check_success(&state, stream, request).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(json_request(&sent[0].body)["temperature"], json("0.5"));
    assert!(!json_request(&sent[1].body).contains_key("temperature"));
}

#[rstest]
#[case::disabled(false, 1)]
#[case::one_resend(true, 2)]
#[tokio::test]
async fn fallback_cooldown_limits_422_resends_to_the_drop_params_policy(
    #[case] enabled: bool,
    #[case] allowed: usize,
) {
    let mut replies = vec![reply("422 Unprocessable Entity", &HEADERS, REJECTED); allowed];
    replies.push(reply("200 OK", &HEADERS, ANSWER_JSON));
    let upstream = serve_each(replies).unwrap();
    let groups = config(upstream.address);
    let settings = format!("{groups}litellm_settings: {{drop_params: {enabled}}}\n");
    let state = cooldown_state(&settings);
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let mut request = json_request(BACKUP);
    request.insert("temperature".to_owned(), json("0.5"));
    let rejection = completion
        .acompletion(request, Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(
        rejection.failed_deployment_id.as_deref(),
        Some("dep-backup")
    );
    completion
        .acompletion(json_request(PRIMARY), None, None)
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(model_of(&json_request(&sent[allowed].body)), "gpt-4o");
}

const TEXT_MODEL: &str = "text-completion-openai/gpt-3.5-turbo-instruct";

struct PromptReady(Arc<AtomicBool>);

impl<Inner: Subscriber> Layer<Inner> for PromptReady {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let metadata = event.metadata();
        if metadata.target() == "betterlite_openai::text_completion_execution::log"
            && metadata.fields().field("messages").is_some()
        {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

async fn early_timeout_after_preparation(state: &Arc<ServerState>, preparation: Preparation) {
    let handle = logging(0.0_f64);
    let attempts = Arc::new(timed_attempts(state, &handle, &[BACKUP_API], preparation));
    let completion = timed_router(state, Arc::clone(&attempts), false);
    let request = intake_request(state, Some("100")).await;
    let error = completion
        .acompletion(request, Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    assert_deadline(&handle, true, &attempts, BACKUP_API);
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 1);
    let ids = [String::from("dep-backup")];
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
}

#[tokio::test]
async fn fallback_cooldown_azure_credential_lookup_precedes_the_timeout_window() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("408 Request Timeout", &HEADERS, PROVIDER_TIMEOUT),
    ])
    .unwrap();
    let params = format!("api_base: 'http://{}'", upstream.address);
    let groups = groups_with_backup(upstream.address, "azure/gpt-4o", &params, "backup");
    let mut state = cooldown_state(&format!("{groups}  allowed_fails: 0\n"));
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AZURE_OPENAI_API_KEY".to_owned(), "loaded-key".to_owned());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let runtime = &mut Arc::get_mut(&mut state).unwrap().azure_runtime;
    Arc::make_mut(&mut runtime.composition).live_secrets = Some(secrets);
    early_timeout_after_preparation(&state, Preparation::Azure(reader)).await;
    let sent = upstream.finish().unwrap();
    assert!(
        sent[1]
            .line
            .starts_with("POST /openai/deployments/gpt-4o/chat/completions")
    );
    assert!(
        sent[1]
            .head
            .to_ascii_lowercase()
            .contains("api-key: loaded-key")
    );
}

fn text_state(address: SocketAddr) -> Arc<ServerState> {
    let params = format!("api_base: 'http://{address}/v1', api_key: backup-key");
    let groups = groups_with_backup(address, TEXT_MODEL, &params, "backup");
    cooldown_state(&format!("{groups}  allowed_fails: 0\n"))
}

#[tokio::test]
async fn fallback_cooldown_text_prompt_conversion_precedes_the_timeout_window() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("408 Request Timeout", &HEADERS, PROVIDER_TIMEOUT),
    ])
    .unwrap();
    let state = text_state(upstream.address);
    let prepared = Arc::new(AtomicBool::new(false));
    let subscriber = registry().with(PromptReady(Arc::clone(&prepared)));
    early_timeout_after_preparation(&state, Preparation::Text(prepared))
        .with_subscriber(subscriber)
        .await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent[1].line, "POST /v1/completions HTTP/1.1");
    assert_eq!(json_request(&sent[1].body)["prompt"], json(r#""hi""#));
}

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
#[tokio::test]
async fn fallback_cooldown_keeps_the_text_bridge_answer(#[case] stream: bool) {
    let answer = if stream {
        let events = concat!(
            r#"data: {"id":"cmpl-1","object":"text_completion","created":7,"model":"gpt-3.5-turbo-instruct","choices":[{"index":0,"text":"hi","logprobs":null,"finish_reason":null}]}"#,
            "\n\n",
            r#"data: {"id":"cmpl-1","object":"text_completion","created":7,"model":"gpt-3.5-turbo-instruct","choices":[{"index":0,"text":"","logprobs":null,"finish_reason":"stop"}]}"#,
            "\n\ndata: [DONE]\n\n"
        );
        reply("200 OK", &[("content-type", "text/event-stream")], events)
    } else {
        let body = r#"{"id":"cmpl-1","object":"text_completion","created":7,"model":"gpt-3.5-turbo-instruct","choices":[{"index":0,"text":"hello","finish_reason":"stop","logprobs":null}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
        reply("200 OK", &HEADERS, body)
    };
    let upstream = serve_each(vec![answer]).unwrap();
    let state = text_state(upstream.address);
    check_success(&state, stream, json_request(BACKUP)).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent[0].line, "POST /v1/completions HTTP/1.1");
    assert_eq!(json_request(&sent[0].body)["stream"], Json::Bool(stream));
}

fn backup_transport(state: &mut ServerState) -> TaskTracker {
    let chat = Arc::get_mut(&mut state.executor).unwrap();
    let tasks = TaskTracker::new();
    chat.vertex_chat = vertex_chat_runtime(&state.config, chat, &tasks, &state.shared).unwrap();
    let backup = &chat.deployments[1].model_id;
    let clients = Arc::make_mut(&mut chat.client.deployments);
    let client = clients.get_mut(backup).unwrap();
    client.tracker = TaskTracker::new();
    client.tracker.clone()
}

async fn prepared_backup(
    model: &str,
    credentials: &str,
    secrets: Option<LiveSecrets>,
) -> ProviderRequest {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("408 Request Timeout", &HEADERS, PROVIDER_TIMEOUT),
    ])
    .unwrap();
    let params = format!("api_base: 'http://{}'{credentials}", upstream.address);
    let groups = groups_with_backup(upstream.address, model, &params, "backup");
    let mut state = cooldown_state(&format!("{groups}  allowed_fails: 0\n"));
    let raw = Arc::get_mut(&mut state).unwrap();
    if let Some(live) = secrets {
        let runtime = raw.anthropic_runtime.runtime.as_mut().unwrap();
        Arc::get_mut(runtime).unwrap().secrets = live;
    }
    let tracker = backup_transport(raw);
    assert!(tracker.is_empty());
    early_timeout_after_preparation(&state, Preparation::Transport(tracker.clone())).await;
    assert!(tracker.is_empty());
    let mut sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    sent.pop().unwrap()
}

#[rstest]
#[case::generate("ollama/llama3.1", "/api/generate")]
#[case::chat("ollama_chat/llama3.1", "/api/chat")]
#[tokio::test]
async fn fallback_cooldown_counts_an_early_buffered_ollama_408(
    #[case] model: &str,
    #[case] path: &str,
) {
    let sent = prepared_backup(model, ", api_key: ollama-key", None).await;
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    assert_eq!(json_request(&sent.body)["stream"], Json::Bool(false));
}

#[tokio::test]
async fn fallback_cooldown_anthropic_credentials_precede_the_timeout_window() {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().insert(
        "ANTHROPIC_API_KEY".to_owned(),
        "loaded-anthropic-key".to_owned(),
    );
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let sent = prepared_backup("anthropic/claude-3-haiku-20240307", "", Some(secrets)).await;
    assert!(
        reader
            .reads
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "ANTHROPIC_API_KEY")
    );
    assert!(sent.head.contains("loaded-anthropic-key"));
    assert!(sent.line.starts_with("POST /v1/messages"));
}

#[tokio::test]
async fn fallback_cooldown_vertex_gemini_token_precedes_the_timeout_window() {
    let pem = include_str!(
        "../../../../utility_routes/provider_counter/vertex/fixtures/service_account_key.pem"
    );
    let key = pem.replace('\n', "\\n");
    let account = format!(
        r#"{{"type":"service_account","project_id":"oracle-project","private_key_id":"key-id","private_key":"{key}","client_email":"sa@oracle-project.iam.gserviceaccount.com","universe_domain":"oracle.example"}}"#
    );
    let credentials = format!(
        ", vertex_project: oracle-project, vertex_location: us-central1, vertex_credentials: '{account}'"
    );
    let sent = prepared_backup("vertex_ai/gemini-2.5-flash", &credentials, None).await;
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer ")
    );
    assert!(json_request(&sent.body).contains_key("contents"));
}

#[tokio::test]
async fn fallback_cooldown_bedrock_converse_signing_precedes_the_timeout_window() {
    let credentials = ", aws_access_key_id: test-access, aws_secret_access_key: test-secret, aws_region_name: us-east-1";
    let sent = prepared_backup(
        "bedrock/converse/anthropic.claude-3-sonnet-20240229-v1:0",
        credentials,
        None,
    )
    .await;
    assert!(sent.line.contains("/converse "));
    assert!(
        sent.head
            .contains("AWS4-HMAC-SHA256 Credential=test-access/")
    );
    assert!(json_request(&sent.body).contains_key("messages"));
}

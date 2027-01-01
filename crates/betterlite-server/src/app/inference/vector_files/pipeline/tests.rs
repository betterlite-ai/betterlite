#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Sent;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_setup::RequestMap;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use tower::ServiceExt as _;

use super::VectorFileProcessor;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::vector_file_mutation_routes::routes as mutation_routes;
use crate::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::processing::{
    ProcessorSettings, VectorFileCall, VectorFileProcessing, VectorFileReply,
};
use crate::api::vector_file_routes::routes as read_routes;
use crate::api::vector_file_routes::state::VectorFileRoutesState;
use crate::api::vector_file_routes::tests::support::{
    Catalog, Grants, NoCache, NoRows, Reply, Tables, World, context, header, json, locked, object,
    settings,
};
use crate::app::inference::pre_call::{step_over, step_settings};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::vector_files::calls::catalog::{FileCatalog, with_resolution};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::CallFailure;
use crate::messages_call::outcome::MessagesOutcome;
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::route_read_through::ModelReadThrough;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::state::ServerState;
use crate::state::shared::SharedCli;

const OK: &str = r#"{"id":"file_7","object":"vector_store.file"}"#;
const MISSING: &str = r#"{"error":{"message":"file missing","type":"invalid_request_error","param":"file_id","code":"no_file"}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const CALL_ID: &str = "call-7";
const CREATE_PATH: &str = "/v1/vector_stores/vs_a/files";
const RETRIEVE_PATH: &str = "/v1/vector_stores/vs_a/files/file_7";

struct Harness {
    files: Arc<VectorFileRoutesState<Catalog, Grants>>,
    mutations: Arc<VectorFileMutationRoutesState<Catalog, Grants>>,
    processor: Arc<VectorFileProcessor>,
    hooks: Arc<RecordingProxyHooks>,
    statuses: Arc<RecordingStatusWriter>,
    refreshed: Arc<InstallingReadThrough>,
    // the key fields every request's caller carries
    caller: String,
}

// what a test changes from the plain routed setup: the caller's key, general_settings lines, the router, the read-through, a CLI model and a CLI api_base
struct Setup<'text> {
    key: &'text str,
    general: &'text str,
    routed: bool,
    read_through: bool,
    user_model: Option<&'text str>,
    cli_base: Option<&'text str>,
}

// the registry refresh a replica runs on a model it does not know: here it installs the config's router
struct InstallingReadThrough {
    state: Arc<ServerState>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelReadThrough for InstallingReadThrough {
    async fn attempt_model(&self, model: &str) -> bool {
        locked(&self.asked).push(model.to_owned());
        install_router(&self.state, false)
    }
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

// vs-group's deployment sits on one mock and litellm_settings.api_base on the other, so each request shows which client ran
fn config_source(deployed: SocketAddr, direct: SocketAddr, general: &str) -> String {
    format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-one}}
    litellm_params:
      model: openai/text-embedding-3-small
      api_key: sk-deployment
      api_base: http://{deployed}
litellm_settings:
  api_base: http://{direct}
router_settings:
  num_retries: 0
{general}"
    )
}

fn configured(deployed: SocketAddr, direct: SocketAddr, routed: bool) -> Harness {
    let setup = Setup {
        key: "{}",
        general: "",
        routed,
        read_through: false,
        user_model: None,
        cli_base: None,
    };
    set_up(deployed, direct, &setup)
}

fn set_up(deployed: SocketAddr, direct: SocketAddr, setup: &Setup<'_>) -> Harness {
    let source = config_source(deployed, direct, setup.general);
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned())]);
    let state = state_from(&source, &environment);
    if setup.routed {
        assert!(install_router(&state, false));
    }
    let (hooks, statuses) = recorders(&state);
    let calls = router_calls(&state).unwrap();
    let mut built = VectorFileProcessor::new(&state, &calls);
    let refreshed = Arc::new(InstallingReadThrough {
        state: Arc::clone(&state),
        asked: Mutex::new(Vec::new()),
    });
    if setup.read_through {
        built.read_through = Some(Arc::<InstallingReadThrough>::clone(&refreshed));
    }
    if let Some(model) = setup.user_model {
        built.user_model = Some(model.to_owned());
    }
    if let Some(base) = setup.cli_base {
        flag_api_base(&state, &mut built, base);
    }
    let processor = Arc::new(built);
    let (files, mutations) = route_states(Arc::<VectorFileProcessor>::clone(&processor));
    Harness {
        files,
        mutations,
        processor,
        hooks,
        statuses,
        refreshed,
        caller: setup.key.to_owned(),
    }
}

// B10486's stand-in for the --api_base flag: the pre-call step copies it into the data and the processor trusts it
fn flag_api_base(state: &Arc<ServerState>, built: &mut VectorFileProcessor, base: &str) {
    let cli = SharedCli {
        user_model: None,
        cli_overrides: CliOverrides {
            temperature: None,
            request_timeout: None,
            max_tokens: None,
            api_base: Some(base.to_owned()),
            headers: None,
        },
    };
    let defaults = ModelDefaults::from(&state.config.sections.moderation_model);
    built.cli_base = Some(base.to_owned());
    built.pre_call = step_over(state, step_settings(&state.config, defaults, cli));
}

// B8399's recording hooks and status writer, installed on the state's ProxyLogging
fn recorders(state: &ServerState) -> (Arc<RecordingProxyHooks>, Arc<RecordingStatusWriter>) {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let statuses = Arc::new(RecordingStatusWriter::default());
    install_request_status_writer(
        &state.shared.proxy_logging,
        Arc::<RecordingStatusWriter>::clone(&statuses),
    );
    (hooks, statuses)
}

// the route modules' own store and grant fakes, over the processing value under test
fn route_states(
    processing: Arc<dyn VectorFileProcessing>,
) -> (
    Arc<VectorFileRoutesState<Catalog, Grants>>,
    Arc<VectorFileMutationRoutesState<Catalog, Grants>>,
) {
    let files = Arc::new(VectorFileRoutesState {
        catalog: None,
        grants: Arc::new(Grants::default()),
        managed_files: None,
        require_managed_files: false,
        registry: None,
        database: false,
        cache: Arc::new(NoCache),
        rows: Arc::new(NoRows),
        permissions: Arc::new(World),
        teams: Arc::new(World),
        session_teams: Arc::new(World),
        tables: Arc::new(Tables),
        processing,
        settings: settings(),
    });
    let mutations = Arc::new(VectorFileMutationRoutesState {
        files: Arc::clone(&files),
        request_body: RequestBodySettings::default(),
        limits: ApiLimits::default(),
    });
    (files, mutations)
}

// the read routes answer GET and the mutation routes every other method, as B10487 mounts them
async fn send(harness: &Harness, method: &str, uri: &str, payload: &str) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", CALL_ID)
        .extension(context(&harness.caller))
        .body(Body::from(payload.to_owned()))
        .unwrap();
    let router = if method == "GET" {
        read_routes(Arc::clone(&harness.files))
    } else {
        mutation_routes(Arc::clone(&harness.mutations))
    };
    read_reply(router.oneshot(request).await.unwrap()).await
}

async fn read_reply(response: Response) -> Reply {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap(),
    }
}

fn assert_sent(sent: &Sent, line: &str, key: &str) {
    assert_eq!(sent.line, format!("{line} HTTP/1.1"));
    let head = sent.head.to_ascii_lowercase();
    assert!(
        head.contains(&format!("authorization: bearer {key}")),
        "{head}"
    );
}

// a provider failure with its own type and param, as the call steps hand one to the exception handler
fn conflict() -> LlmApiFailure {
    LlmApiFailure::from(CallFailure {
        status: Some(409),
        message: "file busy".to_owned(),
        error_type: Some("file_conflict_error".to_owned()),
        param: Some("file_id".to_owned()),
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    })
}

fn error_field(reply: &Reply, pointer: &str) -> Option<String> {
    let body = serde_json::to_value(&reply.body).unwrap();
    body.pointer(pointer)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

// the processor's answer to one call over the data, with the exception handler's response for a failure
async fn processed(
    harness: &Harness,
    route_type: RouteType,
    data: &mut JsonObject,
) -> Result<VectorFileReply, Response> {
    let caller = context(&harness.caller);
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let (parts, ()) = Request::post(CREATE_PATH).body(()).unwrap().into_parts();
    let route_settings = settings();
    let call = VectorFileCall {
        data: &mut *data,
        request: &parts,
        key,
        route_type,
        model: None,
        settings: &route_settings,
    };
    match harness.processor.process(call).await {
        Ok(reply) => Ok(reply),
        Err(failure) => Err(harness
            .processor
            .handle_exception(failure, data, key, &route_settings)
            .await),
    }
}

// a stream outcome as the call steps would hand one to the tail, and the logging object a retrieve call holds
fn stream_outcome() -> MessagesOutcome {
    let items: ItemStream = stream::empty().boxed();
    MessagesOutcome::Stream {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        hidden: JsonMap::new(),
    }
}

fn retrieve_logging(harness: &Harness) -> Mutex<LoggingState> {
    let redactor = &harness.processor.state.redactor;
    let kwargs = RequestMap::new();
    let logged = logging_state(
        redactor,
        "avector_store_file_retrieve",
        "",
        CALL_ID,
        &kwargs,
    );
    Mutex::new(logged.unwrap())
}

#[tokio::test]
async fn create_without_model_reaches_the_sdk_with_the_environment_key() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(answered.body, json(OK));
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    assert_eq!(header(&answered, "x-litellm-version"), "1.105.1");
    assert_sent(
        &direct.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    let calls = harness.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AvectorStoreFileCreate)]
    );
    assert_eq!((calls.successes, calls.headers, calls.failures), (1, 1, 0));
}

#[tokio::test]
async fn create_with_the_group_model_reaches_the_deployment() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let payload = r#"{"file_id":"file_7","model":"vs-group"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(answered.body, json(OK));
    assert_sent(
        &deployed.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::list("GET", CREATE_PATH, "", "GET /vector_stores/vs_a/files")]
#[case::retrieve("GET", RETRIEVE_PATH, "", "GET /vector_stores/vs_a/files/file_7")]
#[case::content(
    "GET",
    "/v1/vector_stores/vs_a/files/file_7/content",
    "",
    "GET /vector_stores/vs_a/files/file_7/content"
)]
#[case::update(
    "POST",
    RETRIEVE_PATH,
    r#"{"attributes":{"tag":"blue"}}"#,
    "POST /vector_stores/vs_a/files/file_7"
)]
#[case::delete("DELETE", RETRIEVE_PATH, "", "DELETE /vector_stores/vs_a/files/file_7")]
#[tokio::test]
async fn file_calls_reach_their_openai_paths(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] payload: &str,
    #[case] target: &str,
) {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let answered = send(&harness, method, uri, payload).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    // is_unbilled_non_inference_call prices the six file calls at 0.0, and update_response_metadata times the SDK call
    assert_eq!(header(&answered, "x-litellm-response-cost"), "0.0");
    assert!(
        answered
            .headers
            .contains_key("x-litellm-response-duration-ms"),
        "{:?}",
        answered.headers
    );
    assert_sent(&direct.finish().unwrap(), target, "sk-direct");
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// route_request's no-model list sends an empty model straight to the SDK; the router would refuse it as an unknown model
#[tokio::test]
async fn retrieve_with_an_empty_model_goes_to_the_sdk_without_a_router_pick() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let caller = context("{}");
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let (parts, ()) = Request::get(RETRIEVE_PATH).body(()).unwrap().into_parts();
    let mut data = object(r#"{"vector_store_id":"vs_a","file_id":"file_7","model":""}"#);
    let processor_settings = settings();
    let call = VectorFileCall {
        data: &mut data,
        request: &parts,
        key,
        route_type: RouteType::VectorStoreFileRetrieve,
        model: None,
        settings: &processor_settings,
    };
    let answered = harness.processor.process(call).await.unwrap();
    assert_eq!(answered.body, json(OK));
    assert_sent(
        &direct.finish().unwrap(),
        "GET /vector_stores/vs_a/files/file_7",
        "sk-direct",
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn upstream_not_found_keeps_the_provider_error_and_the_call_id() {
    let deployed = upstream("200 OK", OK);
    let provider_headers = [
        ("content-type", "application/json"),
        ("x-request-id", "req-file-9"),
    ];
    let direct = serve(
        reply("404 Not Found", &provider_headers, MISSING),
        Duration::ZERO,
    )
    .unwrap();
    let harness = configured(deployed.address, direct.address, true);
    let answered = send(&harness, "GET", RETRIEVE_PATH, "").await;
    assert_eq!(
        answered.status,
        StatusCode::NOT_FOUND,
        "{:?}",
        answered.body
    );
    assert_eq!(
        error_field(&answered, "/error/message").as_deref(),
        Some("file missing")
    );
    assert_eq!(
        error_field(&answered, "/error/type").as_deref(),
        Some("invalid_request_error")
    );
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    // the route's own version, the one its success answer carries too
    assert_eq!(header(&answered, "x-litellm-version"), "1.105.1");
    assert_eq!(header(&answered, "llm_provider-x-request-id"), "req-file-9");
    direct.finish().unwrap();
    assert_eq!(harness.hooks.calls().failures, 1);
    assert!(harness.statuses.statuses().is_empty());
}

// the router picked vs-one before the provider failed, and the failure answer still names no model id (docs/deviations/B10486.yaml)
#[tokio::test]
async fn routed_not_found_answers_the_status_without_a_model_id() {
    let deployed = upstream("404 Not Found", MISSING);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let payload = r#"{"file_id":"file_7","model":"vs-group"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(
        answered.status,
        StatusCode::NOT_FOUND,
        "{:?}",
        answered.body
    );
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    assert!(!answered.headers.contains_key("x-litellm-model-id"));
    assert_sent(
        &deployed.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// the pre-call step stamps litellm_call_id before its hooks run, and the refusal hands that data to the failure answer
#[tokio::test]
async fn pre_call_refusal_answers_with_the_call_id_and_no_request() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    harness.hooks.set_pre_call(Err(ProxyHookError::Http {
        status: 403,
        detail: "blocked file".to_owned(),
    }));
    let answered = send(&harness, "GET", RETRIEVE_PATH, "").await;
    assert_eq!(
        answered.status,
        StatusCode::FORBIDDEN,
        "{:?}",
        answered.body
    );
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    assert_eq!(harness.hooks.calls().failures, 1);
    assert!(harness.hooks.calls().during.is_empty());
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    assert!(harness.statuses.statuses().is_empty());
}

// LiteLLM streams a non-stream record for stream true and fails inside the event stream; the file calls answer JSON (docs/deviations/B10486.yaml)
#[tokio::test]
async fn stream_true_still_answers_the_file_object() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let payload = r#"{"file_id":"file_7","stream":true}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(answered.body, json(OK));
    direct.finish().unwrap();
}

#[tokio::test]
async fn a_stream_outcome_fails_with_a_500() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let caller = context("{}");
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let (parts, ()) = Request::get(RETRIEVE_PATH).body(()).unwrap().into_parts();
    let mut data = object(r#"{"vector_store_id":"vs_a","file_id":"file_7"}"#);
    let processor_settings = settings();
    let call = VectorFileCall {
        data: &mut data,
        request: &parts,
        key,
        route_type: RouteType::VectorStoreFileRetrieve,
        model: None,
        settings: &processor_settings,
    };
    let mut held = JsonMap::new();
    let logged = retrieve_logging(&harness);
    let replied = harness
        .processor
        .replied(&call, &mut held, &logged, stream_outcome())
        .await;
    let Err(LlmApiFailure::Other(plain)) = replied else {
        panic!("a stream outcome is not a vector store file answer");
    };
    assert_eq!(plain.status, Some(500));
    assert_eq!(plain.message, "vector store file calls do not stream");
    assert_eq!(harness.hooks.calls().successes, 0);
}

#[rstest]
#[case::versioned(Some("1.105.1"))]
#[case::unversioned(None)]
#[tokio::test]
async fn a_handled_call_failure_keeps_its_type_param_code_and_the_route_version(
    #[case] version: Option<&str>,
) {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let caller = context("{}");
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let data = object(r#"{"litellm_call_id":"call-7"}"#);
    let mut route_settings = settings();
    route_settings.version = version.map(str::to_owned);
    let response = harness
        .processor
        .handle_exception(conflict(), &data, key, &route_settings)
        .await;
    let answered = read_reply(response).await;
    assert_eq!(answered.status, StatusCode::CONFLICT, "{:?}", answered.body);
    let fields = ["/error/type", "/error/param", "/error/code"]
        .map(|pointer| error_field(&answered, pointer));
    let expected = ["file_conflict_error", "file_id", "409"].map(|text| Some(text.to_owned()));
    assert_eq!(fields, expected);
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    let sent_version = answered
        .headers
        .get("x-litellm-version")
        .and_then(|value| value.to_str().ok());
    assert_eq!(sent_version, version);
}

// route_request retries a not-found against proxy_server.llm_router after the registry refresh installed it
#[tokio::test]
async fn a_registry_refresh_installs_the_first_router_and_the_retry_reaches_the_deployment() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup {
        key: "{}",
        general: "",
        routed: false,
        read_through: true,
        user_model: None,
        cli_base: None,
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let payload = r#"{"file_id":"file_7","model":"vs-group"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(answered.body, json(OK));
    assert_eq!(
        *locked(&harness.refreshed.asked),
        vec!["vs-group".to_owned()]
    );
    assert_sent(
        &deployed.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// without llm_router the key's router_settings never become router_settings_override, so route_request finds no model
#[tokio::test]
async fn key_router_settings_without_a_router_still_find_no_model() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup {
        key: r#"{"router_settings":{"num_retries":2}}"#,
        general: "",
        routed: false,
        read_through: false,
        user_model: None,
        cli_base: None,
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// route_request's user_model branch: without a router a CLI model sends the call to the SDK function
#[tokio::test]
async fn a_cli_model_without_a_router_reaches_the_sdk() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup {
        key: "{}",
        general: "",
        routed: false,
        read_through: false,
        user_model: Some("openai/text-embedding-3-small"),
        cli_base: None,
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_sent(
        &direct.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// resolve_inference_model puts general_settings.completion_model on a model-less call, so the router serves the read
#[tokio::test]
async fn a_model_less_read_takes_the_completion_model_to_the_deployment() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup {
        key: "{}",
        general: "general_settings:\n  completion_model: vs-group\n",
        routed: true,
        read_through: false,
        user_model: None,
        cli_base: None,
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "GET", RETRIEVE_PATH, "").await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_sent(
        &deployed.finish().unwrap(),
        "GET /vector_stores/vs_a/files/file_7",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn failing_during_hook_leaves_the_mocks_without_a_request() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    harness.hooks.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    assert!(harness.statuses.statuses().is_empty());
}

#[rstest]
#[case::create("POST", CREATE_PATH, r#"{"file_id":"file_7"}"#)]
#[case::retrieve("GET", RETRIEVE_PATH, "")]
#[tokio::test]
async fn success_status_is_written_once_per_call(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] payload: &str,
) {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let answered = send(&harness, method, uri, payload).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(
        harness.statuses.statuses(),
        vec![(CALL_ID.to_owned(), RequestStatus::Success)]
    );
}

// LiteLLM's llm_router is None without a router, and route_request has no model to route without a CLI model
#[tokio::test]
async fn without_a_router_the_call_finds_no_model() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, false);
    let payload = r#"{"file_id":"file_7","model":"vs-group"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert_eq!(header(&answered, "x-litellm-call-id"), CALL_ID);
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_route_type_outside_the_six_fails_before_the_pre_call() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let caller = context("{}");
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let (parts, ()) = Request::get(RETRIEVE_PATH).body(()).unwrap().into_parts();
    let original = object(r#"{"vector_store_id":"vs_a","file_id":"file_7"}"#);
    let mut data = original.clone();
    let processor_settings = settings();
    let call = VectorFileCall {
        data: &mut data,
        request: &parts,
        key,
        route_type: RouteType::Completion,
        model: None,
        settings: &processor_settings,
    };
    let Err(LlmApiFailure::Other(plain)) = harness.processor.process(call).await else {
        panic!("acompletion is not a vector store file call");
    };
    assert_eq!(plain.status, None);
    assert!(plain.message.contains("acompletion"), "{}", plain.message);
    assert_eq!(data, original);
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// common_processing_pre_call_logic copies the CLI api_base into data, and route_request then calls the SDK function with it
#[tokio::test]
async fn a_cli_api_base_reaches_the_sdk_for_an_unmanaged_store() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let flagged = upstream("200 OK", OK);
    let base = format!("http://{}", flagged.address);
    let setup = Setup {
        key: "{}",
        general: "",
        routed: false,
        read_through: false,
        user_model: None,
        cli_base: Some(&base),
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let answered = send(&harness, "POST", CREATE_PATH, r#"{"file_id":"file_7"}"#).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_sent(
        &flagged.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// the destination check still refuses a URL the caller put in the body when no flag set one
#[tokio::test]
async fn a_caller_api_base_is_still_refused() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, false);
    let payload = r#"{"file_id":"file_7","api_base":"http://127.0.0.1:1"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// get_custom_headers reads the deployment the router recorded on the logging object, so a routed call names its concrete model
#[tokio::test]
async fn a_routed_create_names_the_deployment_model_in_its_headers() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, true);
    let payload = r#"{"file_id":"file_7","model":"vs-group"}"#;
    let answered = send(&harness, "POST", CREATE_PATH, payload).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert_eq!(
        header(&answered, "x-litellm-model-name"),
        "openai/text-embedding-3-small"
    );
    deployed.finish().unwrap();
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// the key may call only the alias, so an alias rewrite and its authorization would answer 403 where the missing router answers 400
#[tokio::test]
async fn a_key_model_group_alias_without_a_router_leaves_the_model() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let setup = Setup {
        key: r#"{"models":["vs-alias"],"router_settings":{"model_group_alias":{"vs-alias":"vs-group"}}}"#,
        general: "",
        routed: false,
        read_through: false,
        user_model: None,
        cli_base: None,
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let mut data = object(r#"{"vector_store_id":"vs_a","file_id":"file_7","model":"vs-alias"}"#);
    let Err(response) = processed(&harness, RouteType::VectorStoreFileCreate, &mut data).await
    else {
        panic!("no router and no CLI model leave the call without a model");
    };
    let answered = read_reply(response).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    let left = serde_json::to_value(&data).unwrap();
    assert_eq!(left["model"], "vs-alias");
    assert!(left.get("router_settings_override").is_none());
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// route_request sends a request that carries its own router_settings_override to the SDK function when there is no router
#[tokio::test]
async fn a_request_router_override_without_a_router_reaches_the_sdk() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let harness = configured(deployed.address, direct.address, false);
    let mut data = object(
        r#"{"vector_store_id":"vs_a","file_id":"file_7","router_settings_override":{"num_retries":1}}"#,
    );
    let reply = processed(&harness, RouteType::VectorStoreFileCreate, &mut data)
        .await
        .unwrap();
    assert_eq!(reply.body, json(OK));
    assert_sent(
        &direct.finish().unwrap(),
        "POST /vector_stores/vs_a/files",
        "sk-direct",
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

// the --api_base override applies after the model hint's credentials resolve: only its endpoint is called, with the deployment's key
#[tokio::test]
async fn a_cli_api_base_wins_over_the_hint_deployment_base() {
    let deployed = upstream("200 OK", OK);
    let direct = upstream("200 OK", OK);
    let flagged = upstream("200 OK", OK);
    let base = format!("http://{}", flagged.address);
    let setup = Setup {
        key: "{}",
        general: "",
        routed: true,
        read_through: false,
        user_model: None,
        cli_base: Some(&base),
    };
    let harness = set_up(deployed.address, direct.address, &setup);
    let state = &harness.processor.state;
    let catalog = FileCatalog::from_state(state).unwrap();
    let reply = with_resolution(state, "vs_a", async {
        let mut data = catalog
            .credentials_with_provider("vs-group", None)
            .unwrap()
            .unwrap();
        data.insert("vector_store_id".to_owned(), Json::Text("vs_a".to_owned()));
        processed(&harness, RouteType::VectorStoreFileList, &mut data).await
    })
    .await;
    reply.unwrap();
    assert_sent(
        &flagged.finish().unwrap(),
        "GET /vector_stores/vs_a/files",
        "sk-deployment",
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

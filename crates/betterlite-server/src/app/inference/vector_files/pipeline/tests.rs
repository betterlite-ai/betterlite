#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Sent;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use tower::ServiceExt as _;

use super::VectorFileProcessor;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::vector_file_mutation_routes::routes as mutation_routes;
use crate::api::vector_file_mutation_routes::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::processing::{VectorFileCall, VectorFileProcessing};
use crate::api::vector_file_routes::routes as read_routes;
use crate::api::vector_file_routes::state::VectorFileRoutesState;
use crate::api::vector_file_routes::tests::support::{
    Catalog, Grants, NoCache, NoRows, Reply, Tables, World, context, header, json, object, settings,
};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;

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
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

// vs-group's deployment sits on one mock and litellm_settings.api_base on the other, so each request shows which client ran
fn config_source(deployed: SocketAddr, direct: SocketAddr) -> String {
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
"
    )
}

fn configured(deployed: SocketAddr, direct: SocketAddr, routed: bool) -> Harness {
    let source = config_source(deployed, direct);
    let environment = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned())]);
    let state = state_from(&source, &environment);
    if routed {
        assert!(install_router(&state, false));
    }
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
    let calls = router_calls(&state).unwrap();
    let processor = Arc::new(VectorFileProcessor::new(&state, &calls));
    let (files, mutations) = route_states(Arc::<VectorFileProcessor>::clone(&processor));
    Harness {
        files,
        mutations,
        processor,
        hooks,
        statuses,
    }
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
        .extension(context("{}"))
        .body(Body::from(payload.to_owned()))
        .unwrap();
    let router = if method == "GET" {
        read_routes(Arc::clone(&harness.files))
    } else {
        mutation_routes(Arc::clone(&harness.mutations))
    };
    let response = router.oneshot(request).await.unwrap();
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

fn error_field(reply: &Reply, pointer: &str) -> Option<String> {
    let body = serde_json::to_value(&reply.body).unwrap();
    body.pointer(pointer)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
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
    let direct = upstream("404 Not Found", MISSING);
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
    assert_eq!(
        header(&answered, "x-litellm-version"),
        env!("CARGO_PKG_VERSION")
    );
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
    let items: ItemStream = stream::empty().boxed();
    let outcome = MessagesOutcome::Stream {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        hidden: JsonMap::new(),
    };
    let mut held = JsonMap::new();
    let replied = harness
        .processor
        .replied(&call, &mut held, CALL_ID, outcome)
        .await;
    let Err(LlmApiFailure::Other(plain)) = replied else {
        panic!("a stream outcome is not a vector store file answer");
    };
    assert_eq!(plain.status, Some(500));
    assert_eq!(plain.message, "vector store file calls do not stream");
    assert_eq!(harness.hooks.calls().successes, 0);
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

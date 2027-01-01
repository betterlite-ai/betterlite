#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{JOB, JSON_HEADERS, NOT_FOUND, PAGE};
use crate::auth::route_match::admit;
use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::proxy_only::is_proxy_only_error;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::key_auth::tests::models::{install_key, virtual_key_token};
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const MASTER: &str = "Bearer sk-test";
// a key the installed resolver answers as a plain virtual key, not the master key
const VIRTUAL: &str = "Bearer sk-virtual";
const JOBS: &str = "/v1/fine_tuning/jobs";
const CREATE: &str =
    r#"{"model":"gpt-4o-mini","training_file":"file-train","custom_llm_provider":"openai"}"#;
const OPENAI_BODY: &str = r#"{"custom_llm_provider":"openai"}"#;
const RETRIEVE: &str = "/v1/fine_tuning/jobs/ft_a?custom_llm_provider=openai";
// the job a success hook hands back in place of the provider's
const HOOKED_JOB: &str = r#"{"id":"ftjob-hooked","object":"fine_tuning.job","created_at":1720000000,"model":"gpt-4o-mini","status":"queued","training_file":"file-train","organization_id":"org-a","result_files":[],"seed":3,"hyperparameters":{"n_epochs":3}}"#;
// nothing listens here, for a request the route answers before any provider call
const UNUSED: &str = "127.0.0.1:1";

// a master-keyed proxy whose openai finetune_settings row points at the address
fn server(address: &str) -> Arc<ServerState> {
    let source = format!(
        "general_settings:\n  master_key: sk-test\nfinetune_settings:\n  - custom_llm_provider: openai\n    api_base: http://{address}/v1\n    api_key: sk-upstream\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    state_for(&config)
}

// routes::router with both auth layers, as the server builds it
fn gateway(state: &Arc<ServerState>) -> Router {
    router(Arc::clone(state), Router::new(), Router::new())
}

async fn send(app: &Router, key: &str, method: Method, path: &str, body: Option<&str>) -> Response {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, key);
    let request = match body {
        Some(text) => builder
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(text.to_owned())),
        None => builder.body(Body::empty()),
    };
    app.clone().oneshot(request.unwrap()).await.unwrap()
}

async fn answered(response: Response) -> JsonMap {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn text<'body>(body: &'body JsonMap, key: &str) -> Option<&'body str> {
    body.get(key).and_then(JsonValue::as_str)
}

// a hooks service whose success hook answers one fixed body and whose failure hook keeps the error and route of each call
struct FixedHooks {
    answer: JsonValue,
    failures: Mutex<Vec<(ProxyHookError, Option<String>)>>,
}

impl ProxyHooks for FixedHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(async move { Ok(call.data) })
    }

    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async { Ok(()) })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        _call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        let answer = self.answer.clone();
        Box::pin(async move { Ok(answer) })
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        let seen = (input.error.clone(), input.key.request_route);
        self.failures.lock().unwrap().push(seen);
        Box::pin(async { None })
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async { BTreeMap::new() })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[tokio::test]
async fn mount_create_retrieve_list_and_cancel_reach_the_provider() {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_HEADERS, JOB),
        reply("200 OK", &JSON_HEADERS, JOB),
        reply("200 OK", &JSON_HEADERS, PAGE),
        reply("200 OK", &JSON_HEADERS, JOB),
    ])
    .unwrap();
    let app = gateway(&server(&upstream.address.to_string()));
    let created = answered(send(&app, MASTER, Method::POST, JOBS, Some(CREATE)).await).await;
    let retrieved = answered(send(&app, MASTER, Method::GET, RETRIEVE, None).await).await;
    let list_path = format!("{JOBS}?custom_llm_provider=openai");
    let listed = answered(send(&app, MASTER, Method::GET, &list_path, None).await).await;
    let cancel_path = format!("{JOBS}/ft_a/cancel");
    let cancelled =
        answered(send(&app, MASTER, Method::POST, &cancel_path, Some(OPENAI_BODY)).await).await;
    assert_eq!(text(&created, "id"), Some("ftjob-1"));
    assert_eq!(text(&retrieved, "id"), Some("ftjob-1"));
    assert_eq!(text(&listed, "object"), Some("list"));
    assert_eq!(text(&cancelled, "id"), Some("ftjob-1"));
    let requests = upstream.finish().unwrap();
    let lines: Vec<&str> = requests
        .iter()
        .map(|request| request.line.as_str())
        .collect();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(lines[0], "POST /v1/fine_tuning/jobs HTTP/1.1");
    assert_eq!(lines[1], "GET /v1/fine_tuning/jobs/ft_a HTTP/1.1");
    assert!(
        lines[2].starts_with("GET /v1/fine_tuning/jobs"),
        "{}",
        lines[2]
    );
    assert!(!lines[2].contains("ft_a"), "{}", lines[2]);
    assert_eq!(lines[3], "POST /v1/fine_tuning/jobs/ft_a/cancel HTTP/1.1");
    let head = requests[0].head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer sk-upstream"), "{head}");
}

#[tokio::test]
async fn mount_post_on_a_job_without_cancel_answers_405() {
    let app = gateway(&server(UNUSED));
    let response = send(
        &app,
        MASTER,
        Method::POST,
        "/v1/fine_tuning/jobs/ft_a",
        Some(OPENAI_BODY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[rstest]
#[case::bare_list(Method::GET, "/fine_tuning/jobs")]
#[case::bare_create(Method::POST, "/fine_tuning/jobs")]
#[case::list(Method::GET, "/v1/fine_tuning/jobs")]
#[case::create(Method::POST, "/v1/fine_tuning/jobs")]
#[case::bare_retrieve(Method::GET, "/fine_tuning/jobs/ft_a")]
#[case::retrieve(Method::GET, "/v1/fine_tuning/jobs/ft_a")]
#[case::bare_cancel(Method::POST, "/fine_tuning/jobs/ft_a/cancel")]
#[case::cancel(Method::POST, "/v1/fine_tuning/jobs/ft_a/cancel")]
#[tokio::test]
async fn mount_every_path_without_a_key_answers_401(#[case] method: Method, #[case] path: &str) {
    let app = gateway(&server(UNUSED));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// the gate admits every mounted path: openai_routes names the collection and the cancel path, the job id path is admitted beside it
#[rstest]
#[case::create("/v1/fine_tuning/jobs", "POST")]
#[case::bare_create("/fine_tuning/jobs", "POST")]
#[case::list("/v1/fine_tuning/jobs", "GET")]
#[case::retrieve("/v1/fine_tuning/jobs/ft_a", "GET")]
#[case::bare_retrieve("/fine_tuning/jobs/ft_a", "GET")]
#[case::cancel("/v1/fine_tuning/jobs/ft_a/cancel", "POST")]
#[case::bare_cancel("/fine_tuning/jobs/ft_a/cancel", "POST")]
fn mount_every_path_passes_the_route_match_gate(#[case] path: &str, #[case] method: &str) {
    admit(path, method).unwrap();
}

// a virtual key on create and cancel gets through both auth layers, and the handlers read the UserAPIKeyAuth the key pipeline inserted
#[tokio::test]
async fn mount_virtual_key_creates_and_cancels_through_the_provider() {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_HEADERS, JOB),
        reply("200 OK", &JSON_HEADERS, JOB),
    ])
    .unwrap();
    let mut state = server(&upstream.address.to_string());
    install_key(&mut state, virtual_key_token(&[], &[]));
    let app = gateway(&state);
    let created = answered(send(&app, VIRTUAL, Method::POST, JOBS, Some(CREATE)).await).await;
    let cancel_path = format!("{JOBS}/ft_a/cancel");
    let cancelled = send(&app, VIRTUAL, Method::POST, &cancel_path, Some(OPENAI_BODY)).await;
    let cancelled_job = answered(cancelled).await;
    assert_eq!(text(&created, "id"), Some("ftjob-1"));
    assert_eq!(text(&cancelled_job, "id"), Some("ftjob-1"));
    let requests = upstream.finish().unwrap();
    let lines: Vec<&str> = requests
        .iter()
        .map(|request| request.line.as_str())
        .collect();
    assert_eq!(
        lines,
        [
            "POST /v1/fine_tuning/jobs HTTP/1.1",
            "POST /v1/fine_tuning/jobs/ft_a/cancel HTTP/1.1",
        ]
    );
}

#[rstest]
#[case::job(HOOKED_JOB, "ftjob-hooked")]
#[case::other_shape(r#"{"object":"other"}"#, "ftjob-1")]
#[tokio::test]
async fn mount_success_hook_replaces_the_job_only_with_a_job(
    #[case] answer: &str,
    #[case] expected: &str,
) {
    let upstream = serve_each(vec![reply("200 OK", &JSON_HEADERS, JOB)]).unwrap();
    let state = server(&upstream.address.to_string());
    let hooks = FixedHooks {
        answer: serde_json::from_str(answer).unwrap(),
        failures: Mutex::new(Vec::new()),
    };
    install_hooks_service(&state.shared.proxy_logging, Arc::new(hooks));
    let created =
        answered(send(&gateway(&state), MASTER, Method::POST, JOBS, Some(CREATE)).await).await;
    assert_eq!(text(&created, "id"), Some(expected));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn mount_failure_hook_sees_a_provider_failure() {
    let upstream = serve_each(vec![reply("404 Not Found", &JSON_HEADERS, NOT_FOUND)]).unwrap();
    let state = server(&upstream.address.to_string());
    let hooks = Arc::new(FixedHooks {
        answer: JsonValue::Null,
        failures: Mutex::new(Vec::new()),
    });
    let installed: Arc<FixedHooks> = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, installed);
    let response = send(&gateway(&state), MASTER, Method::GET, RETRIEVE, None).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(hooks.failures.lock().unwrap().len(), 1);
    upstream.finish().unwrap();
}

// an HTTPException on an llm api route reaches the proxy-only failure logging, since the hook gets the key's request_route
#[tokio::test]
async fn mount_http_failure_reaches_the_proxy_only_failure_logging() {
    let state = server(UNUSED);
    let hooks = Arc::new(FixedHooks {
        answer: JsonValue::Null,
        failures: Mutex::new(Vec::new()),
    });
    let installed: Arc<FixedHooks> = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, installed);
    let response = send(&gateway(&state), MASTER, Method::GET, JOBS, None).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let seen = hooks.failures.lock().unwrap().clone();
    let [(error, request_route)] = seen.as_slice() else {
        panic!("the failure hook saw {} calls", seen.len());
    };
    assert!(
        matches!(error, ProxyHookError::Http { status: 400, .. }),
        "{error:?}"
    );
    assert_eq!(request_route.as_deref(), Some(JOBS));
    assert!(is_proxy_only_error(error, None, request_route.as_deref()));
}

#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use futures_util::future::BoxFuture;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    BATCH, CREATE, Seen, answer_of, assert_issuer, config, error_text, seen_lines,
    state_with_entries, upstream, vertex_account,
};
use crate::api::batch_create_route::access::ModelAccess;
use crate::api::batch_read_routes::tests::openai_fallback;
use crate::auth_context::testing::caller_through_key_stage;
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::health_readiness::tests::support::capture_logs;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const JOB: &str = r#"{"name":"projects/example/locations/us-central1/batchPredictionJobs/777","state":"JOB_STATE_PENDING","createTime":"2024-01-01T00:00:00.000000Z","inputConfig":{"gcsSource":{"uris":["gs://bucket/publishers/google/models/gemini-pro/file.jsonl"]}}}"#;
const SUBMIT: &str = r#"{"input_file_id":"gs://bucket/publishers/google/models/gemini-pro/file.jsonl","endpoint":"/v1/chat/completions","completion_window":"24h"}"#;

#[derive(Default)]
struct Capture {
    successes: Mutex<Vec<String>>,
    failure: Mutex<Option<String>>,
}

impl ProxyHooks for Capture {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<Object>, ProxyHookError>> {
        public(&serde_json::to_string(&call.data).unwrap());
        Box::pin(ready(Ok(call.data)))
    }

    fn during_call_hook<'call>(
        &'call self,
        _: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(ready(Ok(())))
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.successes
            .lock()
            .unwrap()
            .push(serde_json::to_string(call.data).unwrap());
        Box::pin(ready(Ok(call.response)))
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        let request = serde_json::to_string(input.request_data).unwrap();
        let payload = format!("{} {request}", input.error);
        assert!(self.failure.lock().unwrap().replace(payload).is_none());
        Box::pin(ready(None))
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(ready(BTreeMap::new()))
    }

    fn set_prompt_templates(&self, _: Arc<dyn PromptTemplates>) {}
}

fn installed(rows: &str) -> Arc<ServerState> {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nlitellm_settings: {{user_url_allowed_hosts: ['127.0.0.1']}}\nmodel_list:\n{rows}"
    );
    state_with_entries(&source, BTreeMap::new())
}

fn app(rows: &str) -> (Router, Arc<Capture>) {
    let server = installed(rows);
    let hooks = Arc::new(Capture::default());
    let capture = Arc::clone(&hooks);
    install_hooks_service(&server.shared.proxy_logging, capture);
    (router(server, Router::new(), Router::new()), hooks)
}

fn row(team: &str, base: &str, location: &str) -> String {
    let account = vertex_account(team);
    format!(
        "  - model_name: model-{team}
    model_info: {{team_id: {team}, id: private-{team}}}
    litellm_params:
      model: vertex_ai/gemini-2.5-flash
      api_base: {base}
      api_key: sk-hidden-{team}
      vertex_credentials: '{account}'
      vertex_project: tenant-{team}
      vertex_location: {location}
"
    )
}

fn public(text: &str) {
    assert!(!text.contains(SLOT));
    assert!(!text.contains("sk-hidden"));
    assert!(!text.contains("private-"));
    assert!(!text.contains("vertex_credentials"));
    assert!(!text.contains("vertex_location"));
    assert!(!text.contains("vertex_project"));
    assert!(!text.contains("PRIVATE KEY"));
    assert!(!text.contains("@example.com"));
    assert!(!text.contains("http://127.0.0.1:"));
}

async fn send(app: &Router, team: &str, method: Method, path: &str, body: &'static str) {
    public(body);
    let key = format!(r#"{{"api_key":"sk-user","team_id":"{team}","models":["model-{team}"]}}"#);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(caller_through_key_stage(&key))
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    public(&format!("{:?}", response.headers()));
    let (status, json) = answer_of(response).await;
    public(&json.to_string());
    assert_eq!(status, StatusCode::OK, "{json}");
}

fn assert_success_hooks(capture: &Capture) {
    assert!(capture.failure.lock().unwrap().is_none());
    let successes = capture.successes.lock().unwrap();
    assert_eq!(successes.len(), 3);
    public(&successes.join("\n"));
}

fn assert_dispatch(seen: &Seen, team: &str, location: &str) {
    let path = format!("/v1/projects/tenant-{team}/locations/{location}/batchPredictionJobs");
    let lines = seen_lines(seen);
    let targets: Vec<_> = lines
        .iter()
        .map(|line| {
            assert_issuer(line, team);
            line.split_once(" Bearer ").unwrap().0.to_owned()
        })
        .collect();
    assert_eq!(
        targets,
        [
            format!("POST {path}"),
            format!("GET {path}/777"),
            format!("POST {path}/777:cancel"),
            format!("GET {path}/777"),
        ]
    );
}

#[rstest]
#[case::north("north", "us-east1")]
#[case::south("south", "europe-west1")]
#[tokio::test]
async fn selected_team_owns_every_call(#[case] team: &str, #[case] location: &str) {
    let (north, first, _north_tasks) = upstream(StatusCode::OK, JOB).await;
    let (south, second, _south_tasks) = upstream(StatusCode::OK, JOB).await;
    let rows = format!(
        "{}{}",
        row("north", &north, "us-east1"),
        row("south", &south, "europe-west1")
    );
    let (gateway, hooks) = app(&rows);
    send(
        &gateway,
        team,
        Method::POST,
        "/vertex_ai/v1/batches",
        SUBMIT,
    )
    .await;
    send(&gateway, team, Method::GET, "/vertex_ai/v1/batches/777", "").await;
    send(
        &gateway,
        team,
        Method::POST,
        "/vertex_ai/v1/batches/777/cancel",
        "{}",
    )
    .await;
    let (selected, other) = if team == "north" {
        (&first, &second)
    } else {
        (&second, &first)
    };
    assert_dispatch(selected, team, location);
    assert!(seen_lines(other).is_empty());
    assert_success_hooks(&hooks);
}

#[tokio::test]
async fn team_key_serves_default() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let (gateway, hooks) = app(&format!(
        "  - model_name: model-east
    model_info: {{team_id: east, id: private-east}}
    litellm_params: {{model: openai/gpt-4o, api_base: {base}, api_key: sk-hidden-east}}"
    ));
    send(&gateway, "east", Method::POST, "/v1/batches", CREATE).await;
    send(&gateway, "east", Method::GET, "/v1/batches/777", "").await;
    send(
        &gateway,
        "east",
        Method::POST,
        "/v1/batches/777/cancel",
        "{}",
    )
    .await;
    assert_eq!(
        seen_lines(&seen),
        [
            "POST /v1/batches Bearer sk-hidden-east",
            "GET /v1/batches/777 Bearer sk-hidden-east",
            "POST /v1/batches/777/cancel Bearer sk-hidden-east"
        ]
    );
    assert_success_hooks(&hooks);
}

#[tokio::test]
async fn fallback_without_team_match() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, BATCH).await;
    let settings = config(&openai_fallback(&base));
    let gateway = router(state_for(&settings), Router::new(), Router::new());
    send(&gateway, "outside", Method::GET, "/v1/batches/777", "").await;
    assert_eq!(seen_lines(&seen), ["GET /v1/batches/777 Bearer sk-env"]);
}

#[tokio::test]
async fn caller_slot_is_never_trusted() {
    let server = installed(&row("north", "https://north.example", "us-east1"));
    let access = ModelAccess::new(&server);
    let caller =
        caller_through_key_stage(r#"{"api_key":"sk-user","team_id":"outside","models":["other"]}"#);
    let raw = format!(r#"{{"{SLOT}":"private-north","input_file_id":"file"}}"#);
    let fields = serde_json::from_str::<JsonObject>(&raw).unwrap();
    let Ok(args) = access.provider_args(&caller.principal, "vertex_ai", &fields) else {
        panic!("no authorized deployment should leave the fallback available");
    };
    assert_eq!(
        serde_json::to_string(&args.fields).unwrap(),
        r#"{"input_file_id":"file"}"#
    );
    assert_eq!(serde_json::to_string(&fields).unwrap(), raw);
    assert!(!args.team);
    assert!(args.key.is_none());
}

#[tokio::test]
async fn team_key_stays_typed() {
    let server = installed(&row("north", "https://north.example", "us-east1"));
    let access = ModelAccess::new(&server);
    let caller = caller_through_key_stage(
        r#"{"api_key":"sk-user","team_id":"north","models":["model-north"]}"#,
    );
    let fields = serde_json::from_str::<JsonObject>(r#"{"api_key":"caller"}"#).unwrap();
    let Ok(args) = access.provider_args(&caller.principal, "vertex_ai", &fields) else {
        panic!("authorized deployment should supply a key");
    };
    assert!(args.team);
    assert!(args.key.is_some());
    assert!(!args.fields.contains_key("api_key"));
    assert!(!format!("{:?}", args.fields).contains("sk-hidden"));
}

#[rstest]
#[case::bad_job(StatusCode::BAD_REQUEST, "bad job")]
#[case::echoed_bearer(
    StatusCode::FORBIDDEN,
    r#"{"error":"private-north rejected {authorization}"}"#
)]
#[tokio::test]
async fn private_on_provider_error(#[case] expected: StatusCode, #[case] body: &'static str) {
    let (base, seen, _tasks) = upstream(expected, body).await;
    let (gateway, hooks) = app(&row("north", &base, "us-east1"));
    let caller = caller_through_key_stage(
        r#"{"api_key":"sk-user","team_id":"north","models":["model-north"]}"#,
    );
    let request = Request::get("/vertex_ai/v1/batches/777")
        .extension(caller)
        .body(Body::empty())
        .unwrap();
    let (logs, _guard) = capture_logs(tracing::Level::ERROR);
    let response = gateway.oneshot(request).await.unwrap();
    let headers = format!("{:?}", response.headers());
    let (status, json) = answer_of(response).await;
    assert_eq!(status, expected);
    let lines = seen_lines(&seen);
    assert_eq!(lines.len(), 1);
    let line = lines.first().unwrap();
    assert_issuer(line, "north");
    let (_, token) = line.split_once(" Bearer ").unwrap();
    assert!(hooks.successes.lock().unwrap().is_empty());
    let failure = hooks.failure.lock().unwrap().take().unwrap();
    let output = logs.contents();
    let observed = format!("{headers} {json} {failure} {output}");
    public(&observed);
    assert!(!observed.contains(token));
    let message = "Batch retrieval failed";
    assert_eq!(error_text(&json, "code"), expected.as_str());
    assert_eq!(error_text(&json, "message"), message);
    assert!(failure.contains(message));
    assert!(output.contains(message));
}

#![cfg(test)]
use axum::extract::FromRequestParts as _;
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::executed_batch_input::provider::{FilesApiProbe as _, HttpFilesApiProbe};
use betterlite_core::api::file_upload_routing::passthrough::{
    DeploymentModels as _, PassthroughUpload, validate_passthrough_upload,
};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::future::BoxFuture;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::task::{JoinSet, yield_now};

use super::super::hooks::guardrails;
use super::super::provider::{Providers, Uncached};
use super::{
    BatchPort, Call, Failure, IntakeCaller, Object, RECORD, ROW, Redact, Upload, assert_internal,
    captured, gateway, routed_state, router, state_for, typed_upload,
};
use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::HttpException;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{
    DuringCall, HeadersCall, PreCall, ProxyHooks, RequestStatusWriter, SuccessCall,
};
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::proxy_router::tests::{TEAM_PUBLIC, install_team_deployments};
use betterlite_azure::azure_files::client::ClientMaterializer as _;
use betterlite_azure::endpoints::get_client::ClientCache as _;
use betterlite_azure::endpoints::identity::client_identity;
use betterlite_azure::endpoints::projection::{self, ClientOutcome, ClientSource, LiteLlmParams};

struct Capture {
    before: OnceCell<Object>,
    after: OnceCell<Object>,
    failure: OnceCell<String>,
    status: OnceCell<(String, RequestStatus)>,
    replace: bool,
    reject: bool,
}
impl ProxyHooks for Capture {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<Object>, Failure>> {
        assert!(matches!(
            call.call_type,
            HookCallType::Known(CallType::AcreateFile)
        ));
        let data = call.data.unwrap();
        self.before.set(data).unwrap();
        Box::pin(async move {
            if self.reject {
                return Err(Failure::Other("pre failed".to_owned()));
            }
            if self.replace {
                let fields=serde_json::from_str(r#"{"litellm_call_id":"replaced","metadata":{"origin":"hook"},"file":{},"purpose":"other"}"#).unwrap();
                Ok(Some(fields))
            } else {
                Ok(None)
            }
        })
    }
    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), Failure>> {
        panic!("no during hook for uploads")
    }
    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, Failure>> {
        assert_eq!(call.response.get("expires_at"), Some(&JsonValue::Null));
        assert_eq!(call.response.get("status"), Some(&JsonValue::Null));
        assert_eq!(call.response.get("status_details"), Some(&JsonValue::Null));
        assert!(call.response.get("litellm_batch_guardrail").is_none());
        self.after.set(call.data.clone()).unwrap();
        Box::pin(async move { Ok(call.response) })
    }
    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.failure.set(input.error.to_string()).unwrap();
        Box::pin(async { None })
    }
    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        panic!("no response header hook for uploads")
    }
    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}
impl RequestStatusWriter for Capture {
    fn update_request_status<'call>(
        &'call self,
        call_id: &'call str,
        status: RequestStatus,
    ) -> BoxFuture<'call, ()> {
        self.status.set((call_id.to_owned(), status)).unwrap();
        Box::pin(async {})
    }
}

fn captured_app(settings: &str, hooks: &Arc<Capture>) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings: {{master_key: sk-test}}\n{settings}"
    ))
    .unwrap();
    let state = state_for(&config);
    let status = Arc::clone(hooks);
    let service = Arc::clone(hooks);
    install_hooks_service(&state.shared.proxy_logging, service);
    install_request_status_writer(&state.shared.proxy_logging, status);
    router(state, Router::new(), Router::new())
}

#[rstest]
#[case::null(false)]
#[case::replacement(true)]
#[tokio::test]
async fn metadata_and_status(#[case] replace: bool) {
    let remote = serve(
        reply("200 OK", &[("content-type", "application/json")], RECORD),
        Duration::ZERO,
    )
    .unwrap();
    let settings = format!(
        "files_settings:\n  - custom_llm_provider: openai\n    api_base: http://{}/v1\n    api_key: sk-provider",
        remote.address
    );
    let capture = Arc::new(Capture {
        replace,
        reject: false,
        before: OnceCell::new(),
        after: OnceCell::new(),
        failure: OnceCell::new(),
        status: OnceCell::new(),
    });
    let app = captured_app(&settings, &capture);
    let guard: Arc<dyn BatchPort> = Arc::new(Redact);
    let bytes = ROW.replace("[]", r#"[{"role":"user","content":"sensitive"}]"#);
    let mut upload =
        Upload::batch(bytes.as_bytes()).part("litellm_metadata", None, r#"{"tag":"ignored"}"#);
    if replace {
        upload = upload.part("litellm_metadata[tag]", None, "kept");
    }
    let (_, response) = upload.send(app.layer(Extension(guard)), 200).await;
    let id = check_hooks(&capture, &response, bytes.len());
    assert!(captured(remote).await.contains("redacted"));
    yield_now().await;
    assert_eq!(capture.status.get(), Some(&(id, RequestStatus::Success)));
}

#[tokio::test]
async fn pre_hook_failure() {
    let capture = Arc::new(Capture {
        replace: false,
        reject: true,
        before: OnceCell::new(),
        after: OnceCell::new(),
        failure: OnceCell::new(),
        status: OnceCell::new(),
    });
    let (_, body) = Upload::note("assistants")
        .send(captured_app("", &capture), 500)
        .await;
    assert_internal(&body, "pre failed");
    assert_eq!(capture.failure.get().unwrap(), "pre failed");
    assert!(capture.after.get().is_none());
    assert!(capture.status.get().is_none());
}

#[tokio::test]
async fn guarded_scan_refusal() {
    let (app, hooks) = gateway("");
    let guard: Arc<dyn BatchPort> = Arc::new(Redact);
    let row = ROW.replace(
        r#""body":{"model":"model_a","messages":[]}"#,
        r#""body":false"#,
    );
    let (_, body) = Upload::batch(row.as_bytes())
        .send(app.layer(Extension(guard)), 400)
        .await;
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
    assert_eq!(hooks.calls().failures, 1);
}

#[tokio::test]
async fn metadata_priority() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let state = state_for(&config);
    let (mut parts, _) = typed_upload().into_parts();
    let context = master_caller();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let key = default_management_auth(None).unwrap();
    let data = serde_json::from_str(
        r#"{"metadata":{"keep":true},"litellm_metadata":{"_guardrail_pipelines":["scan"]}}"#,
    )
    .unwrap();
    let mut call = Call {
        server: &state,
        caller: &caller,
        principal: &context.principal,
        key: &key,
        data,
        azure: None,
        guards: None,
    };
    assert!(guardrails(&call).await.unwrap().is_none());
    call.data
        .insert("metadata".to_owned(), JsonValue::Object(Object::new()));
    let adapter = guardrails(&call).await.unwrap().unwrap();
    assert!(adapter.has_pre_call_guardrails());
    let body = Object::from_iter([("model".to_owned(), JsonValue::from("a"))]);
    let answer = adapter
        .port
        .pre_call(&key, body, CallType::AcreateFile, true)
        .await;
    match answer {
        Ok(output) => assert_eq!(output.get("model").unwrap(), "a"),
        Err(error) => assert!(error.to_string().contains("unavailable")),
    }
}

const DEPLOYMENTS: &str = "general_settings: {master_key: sk-test}
model_list:
  - model_name: team-deployment
    litellm_params: {model: vertex_ai/gemini-1.5-pro}
    model_info: {id: vertex_a}
  - model_name: 'wild-*'
    litellm_params: {model: 'openai/*'}
    model_info: {id: wildcard}
router_settings:
  routing_groups:
    - {group_name: group, models: [team-deployment], routing_strategy: simple-shuffle}";

#[tokio::test]
async fn deployment_selection() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(DEPLOYMENTS)
    .unwrap();
    let state = routed_state(&config);
    let catalog = ConfigCatalog {
        router: state.shared.router.get().unwrap(),
    };
    // The router reads team ownership and public names from database rows.
    install_team_deployments(&catalog.router);
    let check = PassthroughUpload {
        purpose: "batch",
        target_model_names: &[],
        model: Some("team-deployment"),
        target_storage: None,
        team_id: Some("blue"),
    };
    validate_passthrough_upload(&check, Some(&catalog)).unwrap();
    let selected = catalog.model_list("team-deployment", Some("blue")).unwrap();
    assert_eq!(selected.len(), 1);
    let id = selected.first().unwrap().get("id").unwrap();
    assert_eq!(id, &Json::Text("vertex_a".to_owned()));
    let personal = catalog.model_list(TEAM_PUBLIC, Some("team-a")).unwrap();
    assert_eq!(
        personal.first().unwrap().get("team_id").unwrap(),
        &Json::Text("team-a".to_owned())
    );
    let other_team = catalog.model_list(TEAM_PUBLIC, Some("blue")).unwrap();
    assert!(other_team.is_empty());
    assert_eq!(catalog.model_list("group", None).unwrap().len(), 3);
    let matched = catalog.model_list("wild-test", None).unwrap();
    assert_eq!(
        matched.first().unwrap().get("id").unwrap(),
        &Json::Text("wildcard".to_owned())
    );
    assert!(catalog.model_list("absent", None).unwrap().is_empty());
}

#[rstest]
#[case::missing("404 Not Found", true)]
#[case::available("200 OK", false)]
#[tokio::test]
async fn files_probe(#[case] status: &str, #[case] missing: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let state = state_for(&config);
    let providers = Providers(&state);
    let probe = HttpFilesApiProbe { getter: &providers };
    let remote = serve(reply(status, &[], ""), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1/", remote.address);
    assert_eq!(
        probe.lacks_files_api(&base, Some("sk-probe")).await,
        missing
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || remote.finish());
    let request = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(request.line.starts_with("GET /v1/files "));
    assert!(
        request
            .head
            .to_lowercase()
            .contains("authorization: bearer sk-probe")
    );
}

use crate::management_effects::wrapper::default_management_auth;
use betterlite_core::api::file_provider_write::{
    DeleteTarget, FileWriteProviders as _, ProviderCall,
};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::identity::provider_id::ProviderId;

#[tokio::test]
async fn upload_adapter_refuses_deletes() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let state = state_for(&config);
    let providers = Providers(&state);
    assert_eq!(providers.files_config(ProviderId::Openai), None);
    let call = ProviderCall {
        mode: ClientKind::Asynchronous,
        api_base: None,
        api_key: None,
        api_version: None,
        organization: None,
        timeout: FineTuningTimeout::Seconds(1.0),
        max_retries: None,
    };
    let target = DeleteTarget::OpenAi {
        call,
        file_id: "file_a",
    };
    let failure = providers.delete(target).await.unwrap_err();
    assert_eq!(failure.to_string(), "upload does not delete files");
}

#[test]
fn azure_upload_does_not_reuse_clients() {
    let identity = client_identity(None, true, &LiteLlmParams::default(), None);
    let kind = projection::ClientKind::AsyncAzureOpenAi;
    let mut clients = Uncached;
    clients.set(identity.clone(), kind, true);
    assert_eq!(clients.get(&identity), None);
    let outcome = ClientOutcome {
        source: ClientSource::Cached,
        kind,
        inputs: None,
        custom_query: None,
        cache_owned: None,
        identity,
    };
    assert!(clients.materialize(&outcome).unwrap().is_none());
}

fn azure_gateway(
    base: &str,
    version: Option<&str>,
    response: Vec<u8>,
) -> (Router, Arc<RecordingProxyHooks>, Serving) {
    let remote = serve(response, Duration::ZERO).unwrap();
    let setting = version.map_or_else(String::new, |value| format!("\n    api_version: '{value}'"));
    let (app, hooks) = gateway(&format!(
        "files_settings:\n  - custom_llm_provider: azure\n    api_base: http://{}{base}\n    api_key: sk-azure{setting}",
        remote.address
    ));
    (app, hooks, remote)
}

#[tokio::test]
async fn azure_upload_failure() {
    let response = reply(
        "429 Too Many Requests",
        &[("content-type", "text/plain")],
        "slow down",
    );
    let (app, hooks, remote) = azure_gateway(
        "/openai/deployments/blue",
        Some("2025-01-01-preview"),
        response,
    );
    let mut upload = Upload::note("assistants");
    upload.path = "/azure/v1/files";
    let (_, body) = upload.send(app, 429).await;
    assert_eq!(body.pointer("/error/type").unwrap(), "rate_limit_error");
    assert_eq!(body.pointer("/error/message").unwrap(), "slow down");
    let failures = hooks.handed_failures();
    assert_eq!(
        failures.first().unwrap().error,
        Failure::Provider {
            status: 429,
            message: "slow down".to_owned(),
        }
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || remote.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        sent.line,
        "POST /openai/deployments/blue/files?api-version=2025-01-01-preview HTTP/1.1"
    );
    assert!(sent.body.contains("hello"));
}

const DATED_FILES: &str = "/azure/openai/files?api-version=2025-01-01-preview";
const V1_FILES: &str = "/azure/openai/v1/files";
const AZURE_PATH: &str = "/azure/v1/files";

#[rstest]
#[case::path(
    "/azure/v1/files?provider=openai",
    "/azure/",
    Some("2025-01-01-preview"),
    DATED_FILES,
    false
)]
#[case::short(
    "/files?provider=azure",
    "/azure/",
    Some("2025-01-01-preview"),
    DATED_FILES,
    false
)]
#[case::versioned(
    "/v1/files?provider=azure&custom_llm_provider=openai",
    "/azure/",
    Some("2025-01-01-preview"),
    DATED_FILES,
    false
)]
#[case::repeated(
    "/files?provider=openai&provider=azure",
    "/azure/",
    Some("2025-01-01-preview"),
    DATED_FILES,
    false
)]
#[case::preview(AZURE_PATH, "/azure", Some("preview"), V1_FILES, true)]
#[case::latest(AZURE_PATH, "/azure", Some("latest"), V1_FILES, true)]
#[case::v1(AZURE_PATH, "/azure", Some("v1"), V1_FILES, true)]
#[case::default_version(
    AZURE_PATH,
    "/azure",
    None,
    "/azure/openai/files?api-version=2025-02-01-preview",
    false
)]
#[case::case_sensitive(
    AZURE_PATH,
    "/azure",
    Some("V1"),
    "/azure/openai/files?api-version=V1",
    false
)]
#[tokio::test]
async fn azure_upload(
    #[case] path: &str,
    #[case] base: &str,
    #[case] version: Option<&str>,
    #[case] target: &str,
    #[case] bearer: bool,
) {
    let response = reply("200 OK", &[("content-type", "application/json")], RECORD);
    let (app, _, remote) = azure_gateway(base, version, response);
    let mut upload = Upload::note("assistants").part("custom_llm_provider", None, "openai");
    upload.path = path;
    upload.hint = Some("openai");
    let (_, body) = upload.send(app, 200).await;
    assert_eq!(body.get("id").unwrap(), "file_a");
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || remote.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(sent.line, format!("POST {target} HTTP/1.1"));
    let headers = sent.head.to_ascii_lowercase();
    assert_eq!(headers.contains("authorization: bearer sk-azure"), bearer);
    assert_eq!(headers.contains("api-key: sk-azure"), !bearer);
    assert!(sent.body.contains("hello"));
}

fn check_hooks(capture: &Capture, response: &JsonValue, size: usize) -> String {
    let replace = capture.replace;
    let before = capture.before.get().unwrap();
    assert_eq!(before.get("purpose").unwrap(), "batch");
    let file = before.get("file").unwrap();
    assert_eq!(file.get("filename").unwrap(), "input.jsonl");
    assert_eq!(file.get("size").unwrap(), &JsonValue::from(size));
    assert_eq!(file.get("content_type").unwrap(), "text/plain");
    let tag = before
        .get("litellm_metadata")
        .and_then(|bag| bag.get("tag"))
        .and_then(JsonValue::as_str);
    assert_eq!(tag, replace.then_some("kept"));
    let after = capture.after.get().unwrap();
    assert!(!after.contains_key("file") && !after.contains_key("purpose"));
    let summary = after
        .values()
        .find_map(|value| value.get("batch_guardrail"))
        .unwrap();
    assert_eq!(response.get("litellm_batch_guardrail").unwrap(), summary);
    let id = after
        .get("litellm_call_id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    if replace {
        assert_eq!(id, "replaced");
    }
    id.to_owned()
}

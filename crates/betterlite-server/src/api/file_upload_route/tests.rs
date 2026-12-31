#![cfg(test)]
mod lifecycle;
mod vertex;
use crate::api::batch_create_route::tests::routed_state;
use crate::health_readiness::tests::support::capture_logs;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::error_handlers::request::{LocationPart, ValidationIssue};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::DetailBody;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::{router, state_for};

const ROW: &str = r#"{"custom_id":"r1","method":"POST","url":"/v1/chat/completions","body":{"model":"model_a","messages":[]}}"#;
const RECORD: &str = r#"{"id":"file_a","object":"file","bytes":5,"created_at":1,"filename":"note.txt","purpose":"assistants"}"#;

#[rstest]
#[case::text("'1'", "on", "false")]
#[case::flag("true", "yes", "off")]
#[case::fractional("1.5", "1", "0")]
#[tokio::test]
async fn upload_form_and_configuration_edges(
    #[case] value: &str,
    #[case] enabled: &str,
    #[case] disabled: &str,
) {
    let (app, hooks) = gateway("");
    let (_, body) = Upload::note("assistants")
        .part("passthrough", None, enabled)
        .send(app, 400)
        .await;
    assert_eq!(body.pointer("/error/param").unwrap(), "passthrough");
    assert_eq!(hooks.calls().pre_calls, 0);
    let (ready, _, remote) = provider("200 OK", RECORD, "");
    Upload::note("assistants")
        .part("passthrough", None, disabled)
        .send(ready, 200)
        .await;
    assert!(captured(remote).await.contains("hello"));
    let source =
        format!("general_settings: {{master_key: sk-test, max_batch_file_size_mb: {value}}}");
    let result = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source);
    if value == "1.5" {
        assert!(
            matches!(result, Err(ConfigError::InvalidScalar {path, ..}) if path == "general_settings.max_batch_file_size_mb")
        );
    } else {
        assert_eq!(
            result
                .unwrap()
                .sections
                .file_upload_validation
                .max_batch_file_size_mb,
            Some(1)
        );
    }
}

struct Upload<'call> {
    path: &'call str,
    auth: Option<&'call str>,
    hint: Option<&'call str>,
    parts: Vec<MultipartPart>,
}

impl Default for Upload<'_> {
    fn default() -> Self {
        Self {
            path: "/v1/files",
            auth: Some("Bearer sk-test"),
            hint: None,
            parts: Vec::new(),
        }
    }
}

impl Upload<'_> {
    fn part<Data>(mut self, name: &str, filename: Option<&str>, data: Data) -> Self
    where
        Data: AsRef<[u8]>,
    {
        self.parts.push(MultipartPart {
            name: name.to_owned(),
            file_name: filename.map(str::to_owned),
            content_type: filename.map(|_file| "text/plain".to_owned()),
            data: data.as_ref().to_vec(),
        });
        self
    }
    fn note(purpose: &str) -> Self {
        Self::default()
            .part("purpose", None, purpose)
            .part("file", Some("note.txt"), b"hello")
    }
    fn batch(bytes: &[u8]) -> Self {
        Self::default()
            .part("purpose", None, "batch")
            .part("file", Some("input.jsonl"), bytes)
    }
    async fn send(self, app: Router, status: u16) -> (HeaderMap, JsonValue) {
        let mut builder = Request::post(self.path)
            .header("content-type", "multipart/form-data; boundary=example");
        if let Some(auth) = self.auth {
            builder = builder.header("authorization", auth);
        }
        if let Some(hint) = self.hint {
            builder = builder.header("custom-llm-provider", hint);
        }
        let raw = encode("example", &self.parts).unwrap();
        let response = app
            .oneshot(builder.body(Body::from(raw)).unwrap())
            .await
            .unwrap();
        let (head, stream) = response.into_parts();
        let body = to_bytes(stream, 0x0001_0000).await.unwrap();
        assert_eq!(head.status.as_u16(), status, "{body:?}");
        (head.headers, serde_json::from_slice(&body).unwrap())
    }
    async fn reject(self, settings: &str, status: u16, param: Option<&str>) -> String {
        let (app, hooks) = gateway(settings);
        let (_, body) = self.send(app, status).await;
        let error = body.get("error").unwrap();
        assert_eq!(error.get("param"), Some(&JsonValue::from(param)));
        assert_eq!(error.get("type").unwrap(), "invalid_request_error");
        assert_eq!(error.get("code").unwrap(), &status.to_string());
        assert_eq!(hooks.calls().failures, 1);
        assert_eq!(hooks.calls().successes, 0);
        error.get("message").unwrap().as_str().unwrap().to_owned()
    }
}

fn gateway(settings: &str) -> (Router, Arc<RecordingProxyHooks>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: sk-test\n{settings}"
    ))
    .unwrap();
    let state = if config.model_list.is_empty() {
        state_for(&config)
    } else {
        routed_state(&config)
    };
    let hooks = Arc::new(RecordingProxyHooks::default());
    let service = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, service);
    (router(state, Router::new(), Router::new()), hooks)
}

fn provider(
    status: &str,
    body: &str,
    settings: &str,
) -> (Router, Arc<RecordingProxyHooks>, Serving) {
    let remote = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let (app, hooks) = gateway(&format!(
        "{settings}\nfiles_settings:\n  - custom_llm_provider: openai\n    api_base: http://{}/v1\n    api_key: sk-provider",
        remote.address
    ));
    (app, hooks, remote)
}

async fn captured(remote: Serving) -> String {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || remote.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with("POST /v1/files "));
    sent.body
}

#[rstest]
#[case::assistants("assistants")]
#[case::output("assistants_output")]
#[case::batch_output("batch_output")]
#[case::fine_tune("fine-tune")]
#[case::results("fine-tune-results")]
#[case::vision("vision")]
#[case::user_data("user_data")]
#[case::evals("evals")]
#[case::messages("messages")]
#[tokio::test]
async fn file_upload_route(#[case] purpose: &str) {
    let expected = RECORD.replace("assistants", purpose);
    let (app, hooks, remote) = provider("200 OK", &expected, "");
    let (headers, body) = Upload::note(purpose)
        .part("litellm_metadata", None, r#"{"tag":"ignored"}"#)
        .part("litellm_metadata[tag]", None, "kept")
        .send(app, 200)
        .await;
    let mut expected_body = serde_json::from_str::<Object>(&expected).unwrap();
    expected_body.insert("status".to_owned(), JsonValue::Null);
    expected_body.insert("expires_at".to_owned(), JsonValue::Null);
    expected_body.insert("status_details".to_owned(), JsonValue::Null);
    assert_eq!(body, JsonValue::Object(expected_body));
    assert!(headers.contains_key("x-litellm-version"));
    assert!(!headers.contains_key("x-litellm-model-id"));
    assert!(!headers.contains_key("x-litellm-cache-key"));
    assert!(!headers.contains_key("x-litellm-model-api-base"));
    let wire = captured(remote).await;
    assert!(wire.contains("filename=\"note.txt\""));
    assert!(wire.contains("\r\n\r\nhello\r\n"));
    assert!(wire.contains(&format!("name=\"purpose\"\r\n\r\n{purpose}\r\n")));
    assert_eq!(hooks.calls().pre_calls, 1);
    assert_eq!(hooks.calls().successes, 1);
}

#[rstest]
#[case::short("/files", None, None)]
#[case::v1("/v1/files", None, Some("openai"))]
#[case::path("/openai/v1/files", Some("azure"), None)]
#[case::header("/v1/files?custom_llm_provider=azure", Some("openai"), Some("azure"))]
#[case::query("/files?custom_llm_provider=openai", None, Some("azure"))]
#[case::empty("/files?custom_llm_provider=openai", Some(""), Some("azure"))]
#[case::empty_provider("/files?provider=&custom_llm_provider=azure", Some("openai"), None)]
#[tokio::test]
async fn route_aliases(#[case] path: &str, #[case] hint: Option<&str>, #[case] form: Option<&str>) {
    let (app, _, remote) = provider("200 OK", RECORD, "");
    let mut call = Upload::note("assistants");
    call.path = path;
    call.hint = hint;
    if let Some(name) = form {
        call = call.part("custom_llm_provider", None, name);
    }
    let (_, body) = call.send(app, 200).await;
    assert_eq!(body.get("id").unwrap(), "file_a");
    assert!(captured(remote).await.contains("hello"));
}

#[tokio::test]
async fn managed_multi_model_upload() {
    let (app, hooks) = gateway("");
    let (_, body) = Upload::note("assistants")
        .part("target_model_names", None, "model_a,model_b")
        .send(app, 500)
        .await;
    assert_internal(&body, "Managed files hook not found");
    assert_eq!(hooks.calls().failures, 1);
}

#[tokio::test]
async fn upload_partial_failure() {
    let (app, hooks, remote) = provider(
        "429 Too Many Requests",
        r#"{"error":{"message":"slow down","type":"rate_limit_error","param":null}}"#,
        "",
    );
    let (_, body) = Upload::note("assistants").send(app, 429).await;
    assert_eq!(body.pointer("/error/type").unwrap(), "rate_limit_error");
    assert_eq!(body.pointer("/error/code").unwrap(), "429");
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert!(
        body.pointer("/error/message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("slow down")
    );
    assert_eq!(hooks.calls().failures, 1);
    assert_eq!(hooks.calls().successes, 0);
    let failures = hooks.handed_failures();
    let failure = &failures.first().unwrap().error;
    assert!(
        matches!(failure, Failure::Provider { status: 429, message } if message.contains("slow down"))
    );
    assert!(captured(remote).await.contains("hello"));
}

#[tokio::test]
async fn invalid_purpose_400() {
    let message = Upload::note("unknown")
        .reject("", 400, Some("purpose"))
        .await;
    assert_eq!(
        message,
        "Invalid purpose: unknown. Must be one of: ('assistants', 'assistants_output', 'batch', 'batch_output', 'fine-tune', 'fine-tune-results', 'vision', 'user_data', 'evals', 'messages')"
    );
    let traversal = Upload::default()
        .part("purpose", None, "unknown")
        .part("file", Some("../note.txt"), b"hello")
        .reject("", 400, Some("file"))
        .await;
    assert!(traversal.contains("directory traversal"));
    let managed = "litellm_settings: {require_managed_files: true}";
    assert!(
        Upload::note("unknown")
            .reject(managed, 400, None)
            .await
            .starts_with("target_model_names is required")
    );
    assert!(
        Upload::note("unknown")
            .part("target_model_names", None, "model_a")
            .part("model", None, "model_a")
            .reject(managed, 400, None)
            .await
            .starts_with("model is not allowed")
    );
}

#[tokio::test]
async fn batch_validation_before_forward() {
    assert_eq!(
        Upload::batch(b"").reject("", 400, Some("file")).await,
        "Batch input file has no request lines. The file was not forwarded to the provider."
    );
    let (app, _, remote) = provider("200 OK", &RECORD.replace("assistants", "batch"), "");
    Upload::batch(ROW.as_bytes()).send(app, 200).await;
    assert!(captured(remote).await.contains(ROW));
    let large = vec![b'a'; 0x0010_0001];
    let message = Upload::default()
        .part("purpose", None, "assistants")
        .part("file", Some("note.txt"), large)
        .reject("  max_file_size_mb: 1", 413, Some("file"))
        .await;
    assert!(message.contains("read stopped at 1.0 MB"));
    let blocked = Upload::default()
        .part("purpose", None, "assistants")
        .part("file", Some("report.EXE"), b"x")
        .reject("  blocked_file_extensions: [.exe]", 400, Some("file"))
        .await;
    assert!(blocked.contains("is blocked"));
    assert!(
        Upload::note("assistants")
            .reject("  allowed_file_extensions: [.jsonl]", 400, Some("file"))
            .await
            .contains("is not in")
    );
}

#[rstest]
#[case::anchor_only(
    Some("created_at"),
    None,
    "Both expires_after[anchor] and expires_after[seconds] must be provided if expires_after is specified"
)]
#[case::seconds_only(
    None,
    Some("60"),
    "Both expires_after[anchor] and expires_after[seconds] must be provided if expires_after is specified"
)]
#[case::wrong(
    Some("updated_at"),
    Some("60"),
    "expires_after[anchor] must be 'created_at', got 'updated_at'"
)]
#[tokio::test]
async fn expiry_anchor_invalid(
    #[case] anchor: Option<&str>,
    #[case] seconds: Option<&str>,
    #[case] detail: &str,
) {
    let mut call = Upload::note("assistants");
    if let Some(text) = anchor {
        call = call.part("expires_after[anchor]", None, text);
    }
    if let Some(text) = seconds {
        call = call.part("expires_after[seconds]", None, text);
    }
    let message = call.reject("", 400, None).await;
    assert_eq!(
        message,
        if detail.contains('\'') {
            format!("{{'error': \"{detail}\"}}")
        } else {
            format!("{{'error': '{detail}'}}")
        }
    );
}

#[tokio::test]
async fn expiry_seconds_invalid() {
    let call = Upload::note("assistants").part("expires_after[anchor]", None, "created_at");
    let message = call
        .part("expires_after[seconds]", None, "abc")
        .reject("", 400, None)
        .await;
    assert_eq!(
        message,
        r#"{'error': "expires_after[seconds] must be a valid integer, got 'abc': invalid literal for int() with base 10: 'abc'"}"#
    );
    let file = Upload::note("assistants")
        .part("expires_after[anchor]", None, "created_at")
        .part("expires_after[seconds]", Some("value.txt"), b"60")
        .reject("", 400, None)
        .await;
    assert_eq!(
        file,
        "{'error': 'expires_after[seconds] must be a string, not a file upload'}"
    );
}

#[rstest]
#[case::spaces(" 7 ", "7")]
#[case::plus("+3", "3")]
#[case::separated("1_000", "1000")]
#[case::zero("0", "0")]
#[case::negative("-1", "-1")]
#[tokio::test]
async fn client_expiry(#[case] text: &str, #[case] expected: &str) {
    let (app, _, remote) = provider("200 OK", RECORD, "");
    Upload::note("assistants")
        .part("expires_after[anchor]", None, "created_at")
        .part("expires_after[seconds]", None, text)
        .send(app, 200)
        .await;
    let wire = captured(remote).await;
    assert!(wire.contains(&format!(
        "name=\"expires_after[seconds]\"\r\n\r\n{expected}\r\n"
    )));
    assert!(wire.contains("name=\"expires_after[anchor]\"\r\n\r\ncreated_at\r\n"));
}

#[tokio::test]
async fn auth_missing() {
    let (app, hooks) = gateway("");
    let mut call = Upload::note("assistants");
    call.auth = None;
    let (_, body) = call.send(app, 401).await;
    assert_eq!(body.pointer("/error/type").unwrap(), "auth_error");
    assert_eq!(body.pointer("/error/param").unwrap(), "None");
    assert_eq!(body.pointer("/error/code").unwrap(), "401");
    assert_eq!(hooks.calls().pre_calls, 0);
}

#[tokio::test]
async fn auth_invalid() {
    let (app, hooks) = gateway("");
    let mut call = Upload::note("assistants");
    call.auth = Some("Bearer sk-wrong");
    let (_, body) = call.send(app, 400).await;
    assert_eq!(body.pointer("/error/message").unwrap(), "No connected db.");
    assert_eq!(body.pointer("/error/type").unwrap(), "no_db_connection");
    assert!(body.pointer("/error/param").unwrap().is_null());
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
    assert_eq!(hooks.calls().pre_calls, 0);
}

#[rstest]
#[case::purpose(Upload::default().part("file", Some("note.txt"), b"x"), &["purpose"])]
#[case::file(Upload::default().part("purpose", None, "assistants"), &["file"])]
#[case::both(Upload::default(), &["purpose", "file"])]
#[case::unrelated(Upload::default().part("purpose", None, "assistants").part("other", Some("other.txt"), b"x"), &["file"])]
#[tokio::test]
async fn required_upload_fields(#[case] call: Upload<'static>, #[case] expected: &[&str]) {
    let (_, body) = call.send(gateway("").0, 422).await;
    let detail: Vec<_> = expected
        .iter()
        .map(|name| ValidationIssue {
            error_type: "missing".to_owned(),
            loc: vec![
                LocationPart::Field("body".to_owned()),
                LocationPart::Field((*name).to_owned()),
            ],
            msg: "Field required".to_owned(),
        })
        .collect();
    let expected_body = serde_json::to_value(DetailBody { detail }).unwrap();
    assert_eq!(body, expected_body);
}

use super::{
    AzureSettings, BatchPort, Call, Failure, Form, IntakeCaller, Object, create, form, hooks, run,
};
use crate::proxy_logging::ports::batch::BatchHookError;
use axum::Extension;
use axum::extract::{FromRequestParts as _, State};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::CallType;
use betterlite_http_fixture::request::Request as StorageRequest;
use betterlite_http_fixture::server::serve_each;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use futures_util::future::{BoxFuture, FutureExt as _};

fn typed_upload() -> Request<Body> {
    let parts = Upload::note("assistants")
        .part("expires_after[anchor]", None, "created_at")
        .part("expires_after[seconds]", None, "60")
        .parts;
    let encoded = encode("example", &parts).unwrap();
    Request::post("/v1/files")
        .header("content-type", "multipart/form-data; boundary=example")
        .body(Body::from(encoded))
        .unwrap()
}

async fn team_upload(
    setting: &str,
    upstream: Option<String>,
) -> (JsonValue, Arc<RecordingProxyHooks>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings: {{master_key: sk-test}}\n{}",
        upstream.unwrap_or_default()
    ))
    .unwrap();
    let state = if config.model_list.is_empty() {
        state_for(&config)
    } else {
        routed_state(&config)
    };
    let hooks = Arc::new(RecordingProxyHooks::default());
    let service = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, service);
    let fields = format!(
        r#"{{"team_id":"team-a","team_metadata":{{"enforced_file_expires_after":{setting}}},"allowed_model_region":"eu"}}"#
    );
    let auth = caller_through_key_stage(&fields);
    let (mut parts, body) = typed_upload().into_parts();
    parts.extensions.insert(auth);
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let reply = create(State(state), None, caller, Request::from_parts(parts, body))
        .boxed()
        .await;
    if reply.status().is_success() {
        assert_eq!(reply.headers().get("x-litellm-model-region").unwrap(), "eu");
    } else {
        assert_eq!(reply.status(), 500);
    }
    let bytes = to_bytes(reply.into_body(), 0x0001_0000).await.unwrap();
    (serde_json::from_slice(&bytes).unwrap(), hooks)
}

fn assert_internal(body: &JsonValue, message: &str) {
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(body.pointer("/error/message").unwrap(), message);
}

#[rstest]
#[case::seconds(
    r#"{"anchor":"created_at"}"#,
    "is malformed - must contain 'anchor' and 'seconds' keys"
)]
#[case::anchor(
    r#"{"seconds":60}"#,
    "is malformed - must contain 'anchor' and 'seconds' keys"
)]
#[case::wrong(
    r#"{"anchor":"updated_at","seconds":60}"#,
    "has invalid anchor 'updated_at' - must be 'created_at'"
)]
#[case::text(
    r#"{"anchor":"created_at","seconds":"abc"}"#,
    "invalid literal for int() with base 10: 'abc'"
)]
#[tokio::test]
async fn team_expiry_malformed_500(#[case] setting: &str, #[case] reason: &str) {
    let (body, hooks) = team_upload(setting, None).await;
    let message = if reason.starts_with("invalid") {
        reason.to_owned()
    } else {
        format!(
            r#"{{'error': "Server configuration error: team metadata field 'enforced_file_expires_after' {reason}. Contact your team or proxy admin to fix this setting."}}"#
        )
    };
    assert_internal(&body, &message);
    assert_eq!(hooks.calls().failures, 1);
    assert_eq!(hooks.calls().successes, 0);
}

#[rstest]
#[case::absent("null", "60")]
#[case::override_text(r#"{"anchor":"created_at","seconds":"120"}"#, "120")]
#[case::boolean(r#"{"anchor":"created_at","seconds":true}"#, "1")]
#[case::fractional(r#"{"anchor":"created_at","seconds":1.9}"#, "1")]
#[tokio::test]
async fn team_expiry_override(#[case] setting: &str, #[case] expected: &str) {
    let remote = serve(
        reply("200 OK", &[("content-type", "application/json")], RECORD),
        Duration::ZERO,
    )
    .unwrap();
    let upstream = format!(
        "files_settings:\n  - custom_llm_provider: openai\n    api_base: http://{}/v1\n    api_key: sk-provider",
        remote.address
    );
    let (body, hooks) = team_upload(setting, Some(upstream)).await;
    assert_eq!(body.get("id").unwrap(), "file_a");
    assert_eq!(body.get("expires_at"), Some(&JsonValue::Null));
    assert_eq!(body.get("status"), Some(&JsonValue::Null));
    assert_eq!(body.get("status_details"), Some(&JsonValue::Null));
    assert!(body.get("litellm_batch_guardrail").is_none());
    assert_eq!(hooks.calls().successes, 1);
    let wire = captured(remote).await;
    assert!(wire.contains(&format!(
        "name=\"expires_after[seconds]\"\r\n\r\n{expected}\r\n"
    )));
}

#[tokio::test]
async fn create_file_empty_500() {
    let (server, hooks) = recording_server();
    let context = caller_through_key_stage(r#"{"team_id":"team-a"}"#);
    let (mut parts, body) = typed_upload().into_parts();
    parts.extensions.insert(context);
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let principal = &caller.auth.as_ref().unwrap().principal;
    let key = principal.source_key.0.as_ref().unwrap();
    let mut call = Call {
        server: &server,
        caller: &caller,
        principal,
        key,
        data: Object::new(),
        azure: None,
        guards: None,
    };
    let fields = form::decode(&parts, body).await.unwrap();
    let input = Form::try_from(&fields).unwrap();
    let problem = run(&mut call, &input, &parts, None, empty_service)
        .await
        .unwrap_err();
    let response = hooks::failure(&mut call, problem).await;
    assert_eq!(response.status(), 500);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body_json = serde_json::from_slice(&bytes).unwrap();
    assert_internal(
        &body_json,
        "{'error': 'Failed to create file. Please try again.'}",
    );
    assert_eq!(hooks.calls().failures, 1);
    assert_eq!(hooks.calls().successes, 0);
}

#[rstest]
#[case::sdk("assistants")]
#[case::extra_body("vision")]
#[tokio::test]
async fn storage_upload_route(#[case] purpose: &str) {
    let responses =
        ["200 OK", "201 Created", "202 Accepted", "200 OK"].map(|status| reply(status, &[], ""));
    let storage = serve_each(Vec::from(responses)).unwrap();
    let env = BTreeMap::from([
        ("AZURE_STORAGE_ACCOUNT_NAME".to_owned(), "acct".to_owned()),
        ("AZURE_STORAGE_FILE_SYSTEM".to_owned(), "files".to_owned()),
        ("AZURE_STORAGE_ACCOUNT_KEY".to_owned(), "a2V5".to_owned()),
    ]);
    let mut settings = AzureSettings::from_environment(&env).unwrap();
    settings.blob_endpoint = format!("http://{}", storage.address);
    settings.dfs_endpoint = settings.blob_endpoint.clone();
    let (app, hooks, remote) = provider("200 OK", RECORD, "");
    let configured = app.layer(Extension(settings));
    let (_, stored) = Upload::note(purpose)
        .part("target_storage", None, "azure_storage")
        .send(configured.clone(), 200)
        .await;
    assert_eq!(stored.get("bytes").unwrap(), 5_u64);
    assert_eq!(stored.get("filename").unwrap(), "note.txt");
    assert_eq!(stored.get("purpose").unwrap(), purpose);
    assert_eq!(stored.get("status").unwrap(), "uploaded");
    assert_eq!(stored.get("expires_at"), Some(&JsonValue::Null));
    assert_eq!(stored.get("status_details"), Some(&JsonValue::Null));
    assert!(
        stored
            .get("id")
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("file-")
    );
    verify_storage(storage).await;
    let (_, provided) = Upload::note("assistants")
        .part("target_storage", None, "default")
        .send(configured, 200)
        .await;
    assert_eq!(provided.get("id").unwrap(), "file_a");
    assert!(captured(remote).await.contains("hello"));
    assert_eq!(hooks.calls().successes, 2);
}

struct Redact;
impl BatchPort for Redact {
    fn has_pre_call_guardrails(&self) -> bool {
        true
    }
    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        mut data: Object,
        _call_type: CallType,
        guardrails_only: bool,
    ) -> BoxFuture<'call, Result<Object, BatchHookError>> {
        assert!(guardrails_only);
        Box::pin(async move {
            if let Some(content) = data
                .get_mut("messages")
                .and_then(|messages| messages.pointer_mut("/0/content"))
            {
                assert_eq!(content, "sensitive");
                *content = JsonValue::String("redacted".to_owned());
            }
            Ok(data)
        })
    }
}
#[rstest]
#[case::changed(true)]
#[case::unchanged(false)]
#[tokio::test]
async fn batch_guardrail_summary(#[case] changed: bool) {
    let (app, hooks, remote) = provider("200 OK", &RECORD.replace("assistants", "batch"), "");
    let guard: Arc<dyn BatchPort> = Arc::new(Redact);
    let mut second = ROW.replace("r1", "r2");
    if changed {
        second = second.replace("[]", r#"[{"role":"user","content":"sensitive"}]"#);
    }
    let rows = format!("{ROW}\n{second}\n");
    let (_, body) = Upload::batch(rows.as_bytes())
        .send(app.layer(Extension(guard)), 200)
        .await;
    let wire = captured(remote).await;
    assert!(wire.contains(ROW));
    assert!(!wire.contains("sensitive"));
    let report = body.get("litellm_batch_guardrail");
    if changed {
        assert!(wire.contains("redacted"));
        let summary = report.unwrap();
        assert_eq!(summary.get("submitted_records").unwrap(), 2_u64);
        let changes = summary.get("modified_records").unwrap().as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            summary.pointer("/modified_records/0/custom_id").unwrap(),
            "r2"
        );
        assert_eq!(summary.pointer("/modified_records/0/line").unwrap(), 2_u64);
    } else {
        assert!(report.is_none());
        assert!(wire.contains(&rows));
    }
    assert_eq!(hooks.calls().successes, 1);
}

#[rstest]
#[case::null("null")]
#[case::scalar("17")]
#[case::unrelated(r#"{"id":"file_b"}"#)]
#[tokio::test]
async fn success_hook_ignores_non_files(#[case] replacement: &str) {
    let record = r#"{"id":"file_a","object":"file","bytes":5,"created_at":1,"filename":"note.txt","purpose":"assistants","status":"processed","expires_at":121,"status_details":"ready"}"#;
    let (app, hooks, remote) = provider("200 OK", record, "");
    hooks.set_success(Ok(serde_json::from_str(replacement).unwrap()));
    let (_, body) = Upload::note("assistants").send(app, 200).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(record).unwrap());
    assert!(captured(remote).await.contains("hello"));
}
#[tokio::test]
async fn success_hook_file_and_headers() {
    let (app, hooks, remote) = provider("200 OK", RECORD, "");
    let mut replacement =
        serde_json::from_str::<Object>(&RECORD.replace("file_a", "file_b")).unwrap();
    let hidden = serde_json::from_str(
        r#"{"model_id":"dep_a","cache_key":"cache_a","api_base":"https://mock.test/v1?secret=x"}"#,
    )
    .unwrap();
    replacement.insert("_hidden_params".to_owned(), hidden);
    replacement.insert("expires_at".to_owned(), JsonValue::from(181_i64));
    hooks.set_success(Ok(JsonValue::Object(replacement)));
    let (headers, body) = Upload::note("assistants").send(app, 200).await;
    assert_eq!(body.get("id").unwrap(), "file_b");
    assert_eq!(body.get("expires_at").unwrap(), 181_i64);
    assert_eq!(body.get("status"), Some(&JsonValue::Null));
    assert_eq!(body.get("status_details"), Some(&JsonValue::Null));
    assert!(body.get("_hidden_params").is_none());
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "dep_a");
    assert_eq!(headers.get("x-litellm-cache-key").unwrap(), "cache_a");
    assert_eq!(
        headers.get("x-litellm-model-api-base").unwrap(),
        "https://mock.test/v1"
    );
    assert!(captured(remote).await.contains("hello"));
}
#[tokio::test]
async fn post_hook_failure_keeps_remote_file() {
    let (app, hooks, remote) = provider("200 OK", RECORD, "");
    hooks.set_success(Err(Failure::Other("post failed".to_owned())));
    let (_, body) = Upload::note("assistants").send(app, 500).await;
    assert_internal(&body, "post failed");
    assert_eq!(hooks.calls().successes, 1);
    assert_eq!(hooks.calls().failures, 1);
    assert!(captured(remote).await.contains("hello"));
}

#[tokio::test]
async fn invalid_passthrough() {
    let (app, hooks) = gateway("");
    let (_, invalid) = Upload::note("assistants")
        .part("passthrough", None, "invalid")
        .send(app, 422)
        .await;
    assert_eq!(invalid.pointer("/detail/0/type").unwrap(), "bool_parsing");
    assert_eq!(invalid.pointer("/detail/0/loc/1").unwrap(), "passthrough");
    assert_eq!(
        invalid.pointer("/detail/0/msg").unwrap(),
        "Input should be a valid boolean, unable to interpret input"
    );
    assert_eq!(hooks.calls().pre_calls, 0);
}

#[tokio::test]
async fn file_size_boundaries() {
    let (app, _, remote) = provider("200 OK", RECORD, "  max_file_size_mb: 1");
    Upload::default()
        .part("purpose", None, "assistants")
        .part("file", Some("full.txt"), vec![b'a'; 0x0010_0000])
        .send(app, 200)
        .await;
    assert!(captured(remote).await.contains(&"a".repeat(0x0010_0000)));
    let batch = Upload::batch(&vec![b'x'; 0x0010_0001])
        .reject("  max_batch_file_size_mb: 1", 413, Some("file"))
        .await;
    assert!(batch.contains("max_batch_file_size_mb"));
    // Let authentication buffer this request so the upload form's own 16 MiB limit runs.
    assert_multipart_limit("  max_request_size_mb: 18", "file").await;
}

#[tokio::test]
async fn auth_limits_body_before_upload() {
    assert_multipart_limit("", "body").await;
}

async fn assert_multipart_limit(settings: &str, parameter: &str) {
    let (limited, hooks) = gateway(settings);
    let (_, answer) = Upload::batch(&vec![b'a'; 0x0100_0001])
        .send(limited, 413)
        .await;
    assert_eq!(answer.pointer("/error/code").unwrap(), "request_too_large");
    assert_eq!(
        answer.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert_eq!(answer.pointer("/error/param").unwrap(), parameter);
    assert_eq!(hooks.calls().pre_calls, 0);
}

#[tokio::test]
async fn file_anchor_rejected() {
    let message = Upload::note("assistants")
        .part("expires_after[anchor]", Some("value.txt"), b"created_at")
        .part("expires_after[seconds]", None, "60")
        .reject("", 400, None)
        .await;
    assert_eq!(
        message,
        "{'error': 'expires_after[anchor] must be a string, not a file upload'}"
    );
}

#[tokio::test]
async fn load_balanced_upload() {
    let remote = serve(
        reply("200 OK", &[("content-type", "application/json")], RECORD),
        Duration::ZERO,
    )
    .unwrap();
    let (app, _) = gateway(&format!(
        "litellm_settings: {{enable_loadbalancing_on_batch_endpoints: true}}\nmodel_list:\n  - model_name: model_a\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{}/v1\n      api_key: sk-deploy",
        remote.address
    ));
    let (_, file) = Upload::batch(ROW.as_bytes()).send(app, 200).await;
    assert_eq!(file.get("id").unwrap(), "file_a");
    assert!(captured(remote).await.contains(ROW));
}
#[tokio::test]
async fn vertex_shape_validation() {
    let config = "model_list:\n  - model_name: vertex\n    litellm_params: {model: vertex_ai/gemini-1.5-pro}\n    model_info: {id: vertex_a}";
    let message = Upload::batch(ROW.as_bytes())
        .part("model", None, "vertex")
        .part("passthrough", None, "true")
        .reject(config, 400, Some("request"))
        .await;
    assert!(message.contains("native Vertex batch rows"));
}

async fn verify_storage(storage: Serving<Vec<StorageRequest>>) {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || storage.finish());
    let requests = tasks.join_next().await.unwrap().unwrap().unwrap();
    let mut calls = requests.iter();
    assert!(
        calls
            .next()
            .unwrap()
            .line
            .starts_with("GET /files?restype=container ")
    );
    let put = calls.next().unwrap();
    assert!(put.line.starts_with("PUT /files/") && put.line.contains("?resource=file "));
    let append = calls.next().unwrap();
    assert!(
        append.line.starts_with("PATCH ") && append.line.contains("?action=append&position=0 ")
    );
    assert_eq!(append.body, "hello");
    assert!(
        calls
            .next()
            .unwrap()
            .line
            .contains("?action=flush&position=5")
    );
}
use super::{ExpiresAfter, FileObject, Provider};
use crate::state::ServerState;
use betterlite_core::api::file_upload_route::validation::Checked;
fn recording_server() -> (Arc<ServerState>, Arc<RecordingProxyHooks>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let server = state_for(&config);
    let hooks = Arc::new(RecordingProxyHooks::default());
    let service = Arc::clone(&hooks);
    install_hooks_service(&server.shared.proxy_logging, service);
    (server, hooks)
}
fn empty_service<'request>(
    _call: &'request Call<'_>,
    checked: Checked<'request>,
    provider: Provider<'request>,
    model: Option<&'request str>,
    expiry: Option<ExpiresAfter>,
) -> BoxFuture<'request, Result<Option<FileObject>, Failure>> {
    Box::pin(async move {
        assert_eq!(checked.file.data, b"hello");
        assert_eq!(provider, Provider::Hint("openai"));
        assert_eq!(model, None);
        assert_eq!(expiry.unwrap().seconds, 60);
        Ok(None)
    })
}

#[tokio::test]
async fn balanced_upload_inline_base() {
    let answer = reply("200 OK", &[("content-type", "application/json")], RECORD);
    let inline = serve(answer.clone(), Duration::ZERO).unwrap();
    let named = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "credential_list:
  - credential_name: backup
    credential_info: {{}}
    credential_values: {{api_base: 'http://{}/v1', api_key: sk-named}}
model_list:
  - model_name: model_a
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{}/v1
      extra_headers: {{x-upload-source: inline}}
      litellm_credential_name: backup",
        named.address, inline.address
    );
    let (app, _hooks) = vertex::balanced(&source, BTreeMap::new());
    let (logs, _guard) = capture_logs(tracing::Level::WARN);
    let (_, file) = Upload::batch(ROW.as_bytes()).send(app, 200).await;
    assert!(!logs.contents().contains("backup"));
    assert_eq!(file["id"], "file_a");
    let sent = vertex::finish(inline).await.unwrap();
    assert_eq!(sent.line, "POST /v1/files HTTP/1.1");
    assert!(sent.head.contains("Bearer sk-named"));
    assert!(sent.head.contains("x-upload-source: inline"));
    assert!(sent.body.contains(ROW));
    assert!(matches!(
        vertex::finish(named).await,
        Err(FixtureError::NoRequest)
    ));
}

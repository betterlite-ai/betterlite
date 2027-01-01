#![cfg(test)]

use std::fs;
use std::future::IntoFuture as _;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::pillar_runtime::Settings;
use betterlite_http::proxy::base_builder;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_test_ports::refused_port::RefusedPort;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::NamedTempFile;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::subscriber::{set_default, with_default};

use super::PillarGuard;
use super::error::PillarRuntimeError;
use crate::guardrail_base::GuardrailBase;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::settings::GuardrailSettings;
use crate::guardrail_message_scope::Object;
use crate::guardrail_registry::classes::pillar_error::PillarBuildError;
use crate::pillar::headers::KeyContext;
use crate::pillar::settings::{FallbackAction, OnFlaggedAction};
use crate::third_party_init_b::pillar::PillarArgs;

fn args(mode: &str) -> PillarArgs {
    PillarArgs {
        name: "check".to_owned(),
        api_key: Some(SecretString::from("argument")),
        api_base: None,
        on_flagged_action: None,
        event_hook: LitellmParamsMode::One(mode.to_owned()),
        default_on: true,
        async_mode: None,
        persist_session: None,
        include_scanners: None,
        include_evidence: None,
        fallback_on_error: None,
        timeout: None,
    }
}

fn fixture(params: &PillarArgs) -> (GuardrailBase, reqwest::Client) {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), true).unwrap();
    base.settings.guardrail_name = Some(params.name.clone());
    base.settings.default_on = params.default_on;
    base.settings.event_hook = Some(params.event_hook.clone());
    base.settings.timeout = Some(90.0_f64);
    (base, base_builder().build().unwrap())
}

fn build(params: &PillarArgs, settings: &Settings) -> Result<PillarGuard, PillarRuntimeError> {
    let (base, client) = fixture(params);
    PillarGuard::new(params, settings, base, client)
}

fn environment() -> Settings {
    Settings {
        api_key: Some(SecretString::from("environment")),
        api_base: Some("https://env.test".to_owned()),
        on_flagged_action: Some("mask".to_owned()),
        async_mode: Some("y".to_owned()),
        persist_session: Some("OFF".to_owned()),
        include_scanners: Some("no".to_owned()),
        include_evidence: Some("0".to_owned()),
        fallback_on_error: Some("block".to_owned()),
        timeout: Some(" 2.75 ".to_owned()),
    }
}

#[test]
fn arguments_override_environment() {
    let mut params = args("pre_call");
    params.api_base = Some("https://config.test/".to_owned());
    params.on_flagged_action = Some("block".to_owned());
    params.async_mode = Some(false);
    params.persist_session = Some(true);
    params.include_scanners = Some(true);
    params.include_evidence = Some(true);
    params.fallback_on_error = Some("allow".to_owned());
    params.timeout = Some(0.0_f64);
    let guard = build(&params, &environment()).unwrap();
    let resolved = guard.settings;
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "argument");
    assert_eq!(resolved.api_base, "https://config.test/");
    assert_eq!(resolved.on_flagged_action, OnFlaggedAction::Block);
    assert_eq!(resolved.async_mode, Some(false));
    assert_eq!(resolved.persist_session, Some(true));
    assert!(resolved.include_scanners);
    assert!(resolved.include_evidence);
    assert_eq!(resolved.fallback_on_error, FallbackAction::Allow);
    assert_eq!(resolved.timeout, Duration::ZERO);
    assert_eq!(guard.base.settings.timeout, Some(0.0_f64));
}

#[test]
fn environment_overrides_defaults() {
    let mut params = args("pre_call");
    params.api_key = None;
    let guard = build(&params, &environment()).unwrap();
    let resolved = guard.settings;
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "environment");
    assert_eq!(resolved.api_base, "https://env.test");
    assert_eq!(resolved.on_flagged_action, OnFlaggedAction::Mask);
    assert_eq!(resolved.async_mode, Some(true));
    assert_eq!(resolved.persist_session, Some(false));
    assert!(!resolved.include_scanners);
    assert!(!resolved.include_evidence);
    assert_eq!(resolved.fallback_on_error, FallbackAction::Block);
    assert_eq!(resolved.timeout, Duration::from_millis(2750));
    assert_eq!(guard.base.settings.timeout, Some(2.75_f64));
}

#[test]
fn defaults_replace_base_timeout() {
    let guard = build(&args("pre_call"), &Settings::default()).unwrap();
    assert_eq!(guard.settings.api_base, "https://api.pillar.security");
    assert_eq!(guard.settings.on_flagged_action, OnFlaggedAction::Monitor);
    assert_eq!(guard.settings.async_mode, None);
    assert_eq!(guard.settings.persist_session, None);
    assert!(guard.settings.include_scanners);
    assert!(guard.settings.include_evidence);
    assert_eq!(guard.settings.fallback_on_error, FallbackAction::Allow);
    assert_eq!(guard.settings.timeout, Duration::from_secs(5));
    assert_eq!(guard.base.settings.timeout, Some(5.0_f64));
}

#[test]
fn missing_key_stops_construction() {
    let mut params = args("pre_call");
    params.api_key = None;
    let failure = build(&params, &Settings::default()).unwrap_err();
    assert!(matches!(failure, PillarRuntimeError::MissingApiKey));
    assert_eq!(
        failure.to_string(),
        "Couldn't get Pillar API key, either set the `PILLAR_API_KEY` in the environment or pass it as a parameter to the guardrail in the config file"
    );
    assert!(!PillarBuildError::Runtime(Box::new(failure)).skips_startup());
}

#[test]
fn empty_actions_are_quiet() {
    let file = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(file.reopen().unwrap())
        .finish();
    let mut params = args("pre_call");
    params.on_flagged_action = Some(String::new());
    params.fallback_on_error = Some(String::new());
    params.include_evidence = Some(false);
    params.include_scanners = Some(false);
    let mut settings = environment();
    settings.include_evidence = Some("true".to_owned());
    settings.include_scanners = Some("y".to_owned());
    let resolved = with_default(subscriber, || build(&params, &settings).unwrap().settings);
    let logs = fs::read_to_string(file.path()).unwrap();
    assert!(logs.contains("Initialized with on_flagged_action: monitor"));
    assert!(logs.contains("Initialized with fallback_on_error: allow"));
    assert!(!logs.contains("Invalid"));
    assert_eq!(resolved.on_flagged_action, OnFlaggedAction::Monitor);
    assert_eq!(resolved.fallback_on_error, FallbackAction::Allow);
    assert!(!resolved.include_evidence);
    assert!(!resolved.include_scanners);
}

#[test]
fn invalid_options_warn() {
    let file = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(file.reopen().unwrap())
        .finish();
    let mut settings = environment();
    settings.on_flagged_action = Some("BLOCK".to_owned());
    settings.fallback_on_error = Some("deny".to_owned());
    settings.timeout = Some("oops".to_owned());
    settings.async_mode = Some("sometimes".to_owned());
    settings.include_scanners = Some("invalid".to_owned());
    let resolved = with_default(subscriber, || {
        build(&args("pre_call"), &settings).unwrap().settings
    });
    let logs = fs::read_to_string(file.path()).unwrap();
    assert!(logs.contains("Invalid action 'BLOCK', using default"));
    assert!(logs.contains("Invalid fallback action 'deny', using default 'allow'"));
    assert!(logs.contains(
        "Pillar Guardrail: Invalid PILLAR_TIMEOUT value 'oops', falling back to default 5.0s"
    ));
    assert!(logs.contains("Invalid boolean env value 'sometimes' for PILLAR_ASYNC"));
    assert!(logs.contains("Invalid boolean env value 'invalid' for PILLAR_INCLUDE_SCANNERS"));
    assert_eq!(resolved.on_flagged_action, OnFlaggedAction::Monitor);
    assert_eq!(resolved.fallback_on_error, FallbackAction::Allow);
    assert_eq!(resolved.timeout, Duration::from_secs(5));
    assert_eq!(resolved.async_mode, None);
    assert!(resolved.include_scanners);
}

#[rstest]
#[case::negative(-1.0_f64)]
#[case::infinite(f64::INFINITY)]
#[case::not_a_number(f64::NAN)]
#[case::too_large(f64::MAX)]
fn invalid_duration_is_fallible(#[case] seconds: f64) {
    let mut params = args("pre_call");
    params.timeout = Some(seconds);
    let error = build(&params, &environment()).unwrap_err();
    assert!(matches!(error, PillarRuntimeError::Timeout(_)));
    assert!(PillarBuildError::Runtime(Box::new(error)).skips_startup());
}

const DETECTION: &str =
    r#"{"flagged":true,"session_id":"abc","masked_session_messages":[{"content":"hidden"}]}"#;
const REQUEST: &str =
    r#"{"model":"openai/gpt-4o","messages":[{"content":"input"}],"metadata":{"keep":true}}"#;
const RESPONSE: &str = r#"{"choices":[{"message":{"content":"first"}},{"index":1},{"message":null},{"message":{"content":"last"}}]}"#;

struct Endpoint {
    base: String,
    calls: mpsc::Receiver<(HeaderMap, String)>,
    server: JoinSet<io::Result<()>>,
}

async fn endpoint(status: StatusCode, body: &'static str) -> Endpoint {
    let (sender, calls) = mpsc::channel(4);
    let router = Router::new().route(
        "/api/v1/protect",
        post(move |headers: HeaderMap, payload: String| {
            let tx = sender.clone();
            async move {
                tx.try_send((headers, payload)).unwrap();
                (status, body)
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, router).into_future());
    Endpoint {
        base,
        calls,
        server,
    }
}

fn guard(mode: &str, action: &str, base: &str) -> PillarGuard {
    let mut params = args(mode);
    params.api_base = Some(base.to_owned());
    params.on_flagged_action = Some(action.to_owned());
    build(&params, &Settings::default()).unwrap()
}

fn record(data: &mut Object, name: Option<&str>) {
    assert_eq!(name, Some("check"));
    assert_eq!(
        data.insert("recorded".to_owned(), GuardrailValue::Boolean(true)),
        None
    );
}

fn metadata<'data>(data: &'data Object, field: &str) -> &'data Object {
    let Some(GuardrailValue::Object(bucket)) = data.get(field) else {
        panic!("missing {field}");
    };
    bucket
}

#[tokio::test]
async fn uses_injected_catalog() {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let catalog = ModelCatalog::parse(
        br#"{"project-model":{"litellm_provider":"openai","mode":"chat"}}"#,
        UnknownFields::Reject,
    )
    .unwrap();
    let snapshot = CatalogSnapshot::from(Arc::new(catalog));
    let store = CatalogStore::from(Arc::new(snapshot));
    let scanner = guard("pre_call", "monitor", &mock.base).with_catalog(Arc::new(store));
    let mut data =
        serde_json::from_str(&REQUEST.replace("openai/gpt-4o", "project-model")).unwrap();
    scanner
        .run(&mut data, &KeyContext::default())
        .await
        .unwrap();
    let (_, body) = mock.calls.try_recv().unwrap();
    let payload: Object = serde_json::from_str(&body).unwrap();
    assert_eq!(
        payload.get("provider"),
        Some(&GuardrailValue::Text("openai".to_owned()))
    );
    mock.server.shutdown().await;
}

#[tokio::test]
async fn payload_failure_uses_fallback() {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let mut params = args("pre_call");
    params.api_base = Some(mock.base.clone());
    params.fallback_on_error = Some("block".to_owned());
    let scanner = build(&params, &Settings::default()).unwrap();
    let mut data: Object = serde_json::from_str(REQUEST).unwrap();
    data.insert("tools".to_owned(), GuardrailValue::Boolean(false));
    let file = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(file.reopen().unwrap())
        .finish();
    let _capture = set_default(subscriber);
    let error = scanner
        .run(&mut data, &KeyContext::default())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        GuardrailFailure::HttpObject { status: 503, .. }
    ));
    let logs = fs::read_to_string(file.path()).unwrap();
    assert!(
        logs.contains("Pillar Guardrail: API communication failed - the tools field is not a list")
    );
    assert!(mock.calls.is_empty());
    mock.server.shutdown().await;
}

#[rstest]
#[case::pre_mask("pre_call", "mask", "hidden")]
#[case::pre_monitor("pre_call", "monitor", "input")]
#[case::during_mask("during_call", "mask", "hidden")]
#[case::during_monitor("during_call", "monitor", "input")]
#[tokio::test]
async fn pillar_runtime_cases(#[case] mode: &str, #[case] action: &str, #[case] expected: &str) {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let scanner = guard(mode, action, &mock.base);
    let mut data: Object = serde_json::from_str(REQUEST).unwrap();
    data.insert(
        "api_base".to_owned(),
        GuardrailValue::Text("https://other.invalid".to_owned()),
    );
    let key: KeyContext = serde_json::from_str(r#"{"team_id":"team"}"#).unwrap();
    let result = if mode == "pre_call" {
        scanner.pre_call(&mut data, &key, record).await.unwrap()
    } else {
        scanner.moderation(&mut data, &key, record).await.unwrap()
    };
    let messages: GuardrailValue =
        serde_json::from_str(&format!(r#"[{{"content":"{expected}"}}]"#)).unwrap();
    assert_eq!(result.get("messages"), Some(&messages));
    assert_eq!(result.get("recorded"), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        metadata(result, "metadata").get("pillar_flagged"),
        Some(&GuardrailValue::Boolean(true))
    );
    let (headers, body) = mock.calls.try_recv().unwrap();
    assert_eq!(headers.get("authorization").unwrap(), "Bearer argument");
    assert_eq!(headers.get("x-litellm-team-id").unwrap(), "team");
    let payload: Object = serde_json::from_str(&body).unwrap();
    let original: Object = serde_json::from_str(REQUEST).unwrap();
    assert_eq!(payload.get("messages"), original.get("messages"));
    assert!(mock.calls.is_empty());
    mock.server.shutdown().await;
}

#[rstest]
#[case::pre("pre_call")]
#[case::during("during_call")]
#[case::post("post_call")]
#[tokio::test]
async fn detections_pass_through(#[case] mode: &str) {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let scanner = guard(mode, "block", &mock.base);
    let mut data = serde_json::from_str(REQUEST).unwrap();
    let key = KeyContext::default();
    let response = serde_json::from_str(RESPONSE).unwrap();
    let failure = match mode {
        "pre_call" => scanner.pre_call(&mut data, &key, record).await.unwrap_err(),
        "during_call" => scanner
            .moderation(&mut data, &key, record)
            .await
            .unwrap_err(),
        _ => scanner
            .post_call_success(&mut data, &key, &response, record)
            .await
            .unwrap_err(),
    };
    let GuardrailFailure::HttpObject { status, detail } = failure else {
        panic!("expected a detection");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("error"),
        Some(&GuardrailValue::Text(
            "Blocked by Pillar Security Guardrail".to_owned()
        ))
    );
    assert!(!data.contains_key("recorded"));
    assert_eq!(
        metadata(&data, "metadata").get("pillar_flagged"),
        Some(&GuardrailValue::Boolean(true))
    );
    mock.server.shutdown().await;
}

#[tokio::test]
async fn post_preserves_conversation() {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let scanner = guard("post_call", "mask", &mock.base);
    let mut data: Object = serde_json::from_str(REQUEST).unwrap();
    let original = data.clone();
    let response: GuardrailValue = serde_json::from_str(RESPONSE).unwrap();
    let result = scanner
        .post_call_success(&mut data, &KeyContext::default(), &response, record)
        .await
        .unwrap();
    assert_eq!(result, &response);
    assert_eq!(data.get("messages"), original.get("messages"));
    assert!(data.contains_key("recorded"));
    let bucket = metadata(&data, "metadata");
    assert_eq!(bucket.get("keep"), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        bucket.get("pillar_session_id"),
        Some(&GuardrailValue::Text("abc".to_owned()))
    );
    let (_, body) = mock.calls.try_recv().unwrap();
    let payload: Object = serde_json::from_str(&body).unwrap();
    let expected: GuardrailValue =
        serde_json::from_str(r#"[{"content":"input"},{"content":"first"},{"content":"last"}]"#)
            .unwrap();
    assert_eq!(payload.get("messages"), Some(&expected));
    assert_eq!(
        payload.get("model"),
        Some(&GuardrailValue::Text("gpt-4o".to_owned()))
    );
    assert_eq!(
        payload.get("provider"),
        Some(&GuardrailValue::Text("openai".to_owned()))
    );
    mock.server.shutdown().await;
}

#[rstest]
#[case::absent("{}")]
#[case::alternate(r#"{"litellm_metadata":{}}"#)]
#[tokio::test]
async fn post_only_shares_old_buckets(#[case] input: &str) {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let scanner = guard("post_call", "mask", &mock.base);
    let mut data = serde_json::from_str::<Object>(input).unwrap();
    let response = serde_json::from_str(RESPONSE).unwrap();
    scanner
        .post_call_success(&mut data, &KeyContext::default(), &response, record)
        .await
        .unwrap();
    assert!(!data.contains_key("messages"));
    assert!(!data.contains_key("metadata"));
    assert!(data.contains_key("recorded"));
    if input.contains("litellm_metadata") {
        assert_eq!(
            metadata(&data, "litellm_metadata").get("pillar_flagged"),
            Some(&GuardrailValue::Boolean(true))
        );
    }
    let (_, body) = mock.calls.try_recv().unwrap();
    let payload: Object = serde_json::from_str(&body).unwrap();
    let expected: GuardrailValue =
        serde_json::from_str(r#"[{"content":"first"},{"content":"last"}]"#).unwrap();
    assert_eq!(payload.get("messages"), Some(&expected));
    mock.server.shutdown().await;
}

#[rstest]
#[case::disabled(true)]
#[case::gate_error(false)]
#[tokio::test]
async fn skipped_hooks_do_nothing(#[case] default_on: bool) {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let mut params = args("pre_mcp_call");
    params.default_on = default_on;
    params.api_base = Some(mock.base.clone());
    let scanner = build(&params, &Settings::default()).unwrap();
    let mut data: Object = serde_json::from_str(REQUEST).unwrap();
    data.insert("guardrails".to_owned(), GuardrailValue::Boolean(true));
    let original = data.clone();
    let response = serde_json::from_str(RESPONSE).unwrap();
    let key = KeyContext::default();
    assert_eq!(
        scanner.pre_call(&mut data, &key, record).await.unwrap(),
        &original
    );
    assert_eq!(
        scanner.moderation(&mut data, &key, record).await.unwrap(),
        &original
    );
    assert_eq!(
        scanner
            .post_call_success(&mut data, &key, &response, record)
            .await
            .unwrap(),
        &response
    );
    assert_eq!(data, original);
    assert!(mock.calls.is_empty());
    mock.server.shutdown().await;
}

#[rstest]
#[case::absent("{}")]
#[case::empty(r#"{"messages":[]}"#)]
#[case::null(r#"{"messages":null}"#)]
#[tokio::test]
async fn empty_input_skips_api(#[case] input: &str) {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let mut data: Object = serde_json::from_str(input).unwrap();
    let original = data.clone();
    let scanner = guard("pre_call", "block", &mock.base);
    let key = KeyContext::default();
    assert_eq!(scanner.run(&mut data, &key).await.unwrap(), &original);
    scanner.pre_call(&mut data, &key, record).await.unwrap();
    assert!(data.contains_key("recorded"));
    assert!(mock.calls.is_empty());
    mock.server.shutdown().await;
}

#[rstest]
#[case::non_chat("{}")]
#[case::no_messages(r#"{"choices":[{},{"message":null}]}"#)]
#[tokio::test]
async fn no_response_to_scan(#[case] body: &str) {
    let mut mock = endpoint(StatusCode::OK, DETECTION).await;
    let mut data: Object = serde_json::from_str(REQUEST).unwrap();
    let original = data.clone();
    let scanner = guard("post_call", "block", &mock.base);
    let response = serde_json::from_str(body).unwrap();
    assert_eq!(
        scanner
            .post_call_success(&mut data, &KeyContext::default(), &response, record)
            .await
            .unwrap(),
        &response
    );
    assert_eq!(data, original);
    assert!(mock.calls.is_empty());
    mock.server.shutdown().await;
}

#[rstest]
#[case::allow_500(Some(StatusCode::INTERNAL_SERVER_ERROR), "allow")]
#[case::block_500(Some(StatusCode::INTERNAL_SERVER_ERROR), "block")]
#[case::allow_400(Some(StatusCode::BAD_REQUEST), "allow")]
#[case::block_400(Some(StatusCode::BAD_REQUEST), "block")]
#[case::allow_refusal(None, "allow")]
#[case::block_refusal(None, "block")]
#[case::bad_json(Some(StatusCode::OK), "block")]
#[tokio::test]
async fn communication_fallback(#[case] status: Option<StatusCode>, #[case] action: &str) {
    let mut mock = endpoint(status.unwrap_or(StatusCode::OK), "invalid").await;
    let mut params = args("pre_call");
    let refused = RefusedPort::bind().unwrap();
    params.api_base = Some(if status.is_some() {
        mock.base.clone()
    } else {
        format!("http://{}", refused.address)
    });
    params.fallback_on_error = Some(action.to_owned());
    let scanner = build(&params, &Settings::default()).unwrap();
    let mut data: Object = serde_json::from_str(REQUEST).unwrap();
    let mut expected = data.clone();
    let key = KeyContext::default();
    let result = scanner.pre_call(&mut data, &key, record).await;
    if action == "allow" {
        record(&mut expected, Some("check"));
        assert_eq!(result.unwrap(), &expected);
    } else {
        let GuardrailFailure::HttpObject {
            status: code,
            detail,
        } = result.unwrap_err()
        else {
            panic!("expected an unavailable service");
        };
        assert_eq!(code, 503);
        assert!(detail.contains_key("original_error"));
        assert_eq!(data, expected);
    }
    assert_eq!(mock.calls.is_empty(), status.is_none());
    mock.server.shutdown().await;
}

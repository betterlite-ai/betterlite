#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::extract::FromRequestParts as _;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::{Extension, Router};
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::{loader::ConfigLoader, types::Config};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_http::proxy::{UpstreamResponse, pool::PoolError};
use betterlite_http::tls::TlsError;
use betterlite_http_fixture::{error::FixtureError, reply::reply, server::serve};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::{operation::OperationError, transform_retry::TransformRetryError};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_server_base::auth_context::{AuthContext, testing::caller_through_key_stage};
use rand::{SeedableRng as _, rngs::StdRng};
use rcgen::{CertificateParams, KeyPair};
use rstest::rstest;
use std::io::{ErrorKind, Write as _};
use std::sync::{Arc, Mutex};
use std::{cell::Cell, collections::BTreeMap, ffi::CStr, mem, time::Duration};
use tempfile::{NamedTempFile, tempdir};
use tower::ServiceExt as _;

use super::provider_route::embed;
use super::vertex::pooled;
use super::vertex::resolve;
use super::{EmbeddingError, embedding_port_failure, embedding_routes, failed_route, render};
use crate::alerting::bindings::install;
use crate::alerting::bindings::tests::support::{configure, queued};
use crate::api::request_intake::IntakeCaller;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::translations::registry::{install_translations, translation_registry};
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::router_over;
use crate::route_read_through::ModelReadThrough;
use crate::routes::tests::{executor_and_shared, state_for, state_in};
use crate::routing::router_weights::scope;
use crate::server::chat_setup::entry::RowError;
use crate::server::chat_setup::provider_call::CallError;
use crate::server::chat_setup::{ChatSetupError, chat_executor};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult, route_error,
};
use std::sync::atomic::{AtomicUsize, Ordering};
#[derive(serde::Deserialize)]
struct ErrorEnvelope {
    error: ErrorFields,
}
fn installed(list: &str, admitted: &str) -> Arc<ServerState> {
    let lookup = [
        ("EMBED_KEY", "loader"),
        ("MODEL", "openai/embed"),
        ("LITELLM_DROP_PARAMS", "always"),
    ];
    let loader = ConfigLoader {
        lookup: BTreeMap::from(lookup.map(|(key, value)| (key.to_owned(), value.to_owned()))),
    };
    let config = loader.load(&format!("router_settings: {{ignore_invalid_deployments: true, model_group_alias: {{public: emb}}}}\nmodel_list:\n{list}")).unwrap();
    let (chat, shared) = executor_and_shared(&config, loader.lookup, None);
    let entries = serde_saphyr::from_str(admitted).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)))
}
#[rstest]
#[case::generated("")]
#[case::duplicate("id: shared")]
#[tokio::test]
async fn rejected_openai_endpoint_cannot_intercept_the_admitted_row(#[case] info: &str) {
    let rejected = serve(reply("403 Forbidden", &[], "{}"), Duration::ZERO).unwrap();
    let kept = serve(reply("200 OK", &[], EMBEDDING_ANSWER), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb
  model_info: {{ptu_count: -1, {info}}}
  litellm_params: {{model: openai/embed, weight: 1, api_base: http://{}, api_key: rejected}}
- model_name: emb
  model_info: {{{info}}}
  litellm_params: {{model: openai/embed, weight: 1, api_base: http://{}, api_key: selected}}
- model_name: emb
  litellm_params: {{model: huggingface/a/b, mock_response: [1]}}",
        rejected.address, kept.address
    );
    let state = installed(&list, &list);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    let (headers, _) = exchange(adapters::routes(state), adapters::TEXT, StatusCode::OK).await;
    let id = catalog.models[0].id().unwrap();
    assert_eq!(headers["x-litellm-model-id"], id);
    let sent = kept.finish().unwrap();
    assert!(sent.head.contains("authorization: Bearer selected"));
    assert!(matches!(rejected.finish(), Err(FixtureError::NoRequest)));
}
#[tokio::test]
async fn installed_model_reference_reaches_the_hub() {
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: os.environ/MODEL, api_base: http://{}/hub, api_key: own}}",
        upstream.address
    );
    let live = list.replace("os.environ/MODEL", "huggingface/a/b, ssl_verify: true");
    let state = installed(&list, &live);
    assert_eq!(state.executor.deployments[0].litellm_model, "openai/embed");
    let body = r#"{"model":"emb","input":"hello","input_type":"feature-extraction"}"#;
    let answer = post(adapters::routes(state), body, StatusCode::OK).await;
    let reply: MockEmbeddingReply = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.data[0].embedding, [0.25_f64, 0.5_f64]);
    assert_eq!(upstream.finish().unwrap().line, "POST /hub HTTP/1.1");
}
#[tokio::test]
async fn managed_openai_key_keeps_the_startup_mock_in_a_mixed_group() {
    let upstream = serve(reply("429 Too Many Requests", &[], "{}"), Duration::ZERO).unwrap();
    let list = format!("- model_name: emb
  litellm_params: {{model: openai/embed, weight: 0, api_base: http://{}, api_key: os.environ/EMBED_KEY, mock_response: [9]}}
- model_name: emb
  litellm_params: {{model: huggingface/org/embed, mock_response: [1]}}", upstream.address);
    let managed = list
        .replace("os.environ/EMBED_KEY", &adapters::managed_key().await)
        .replace("weight: 0", "weight: 3");
    let state = installed(&list, &managed);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(state.executor.deployments[0].weight, 0);
    let id = catalog.models[0].id().unwrap();
    assert_mock(adapters::routes(state), adapters::TEXT, id, &[9.0]).await;
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}
#[tokio::test]
async fn embedding_defaults_leave_bedrock_chat_id_and_saved_weight_unchanged() {
    let source = "model_list:
- model_name: g
  litellm_params: {model: openai/gpt-4, weight: 1}
- model_name: g
  litellm_params: {model: bedrock/anthropic.claude-v2, aws_region_name: eu-west-1, top_p: 0.7}";
    let original = state_for(&config_for(&source.replace(", top_p: 0.7", "")));
    let expected = &original.executor.deployments[1].model_id;
    let state = state_for(&config_for(source));
    assert_eq!(&state.executor.deployments[1].model_id, expected);
    let mut parts = Request::new(()).into_parts().0;
    parts.extensions.insert(weighted("g", expected));
    parts.extensions.insert(Arc::clone(&state));
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let choice = scope(&caller, Some("g")).await;
    assert_eq!(&choice.pick(&state.executor).unwrap().model_id, expected);
}
fn weighted(group: &str, id: &str) -> AuthContext {
    let saved = format!(r#"{{"router_settings":{{"weights":{{"{group}":{{"{id}":1}}}}}}}}"#);
    caller_through_key_stage(&saved)
}
fn installed_hub(extra: &str) -> Arc<ServerState> {
    let row = "model: huggingface/a/b, mock_response: [1]";
    let list = |suffix: &str| format!("- {{model_name: emb, litellm_params: {{{row}{suffix}}}}}");
    installed(&list(""), &list(extra))
}
async fn assert_mock(router: Router, body: &str, id: &str, vector: &[f64]) {
    let (headers, answer) = exchange(router, body, StatusCode::OK).await;
    assert_eq!(headers["x-litellm-model-id"], id);
    let result: MockEmbeddingReply = serde_json::from_slice(&answer).unwrap();
    assert_eq!(result.data[0].embedding, vector);
}
#[tokio::test]
async fn primary_precedes_weighted_backup() {
    let list = "- {model_name: emb, litellm_params: {model: huggingface/a/b, weight: 0, mock_response: [1]}, model_info: {id: main}}
- {model_name: emb, litellm_params: {model: huggingface/a/b, weight: 5, mock_response: [2]}, model_info: {id: spare}}";
    let live = list
        .replace("main", "main, order: 1")
        .replace("spare", "spare, order: 2");
    let router = adapters::routes(installed(list, &live));
    assert_mock(router, adapters::TEXT, "main", &[1.0]).await;
}
#[rstest]
#[case::alias("public", "emb")]
#[case::deployment_id("pinned", "emb")]
#[case::backend("huggingface/a/b", "emb")]
#[case::wildcard("huggingface/org/embed", "huggingface/*")]
#[tokio::test]
async fn adapter_keeps_installed_settings(#[case] name: &str, #[case] group: &str) {
    let list = "- {model_name: emb, litellm_params: {model: huggingface/a/b, mock_response: [1]}}";
    let live = format!("- model_name: '{group}'
  model_info: {{id: pinned}}
  litellm_params: {{model: huggingface/a/b, mock_response: [1], weight: 3, rpm: 30, tpm: 120, timeout: 0.125}}");
    let state = installed(list, &live);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let (row, _) = resolve(&state, &catalog.models[0]).unwrap();
    assert_eq!(row.model_id, catalog.models[0].id().unwrap());
    assert_eq!(state.executor.deployments[0].weight, 0);
    assert_eq!((row.weight, row.rpm, row.tpm), (3, 30, 120));
    assert_eq!(row.timeout, Duration::from_millis(125));
    assert!(row.global_drop_params);
    let body = format!(r#"{{"model":"{name}","input":"hello"}}"#);
    assert_mock(adapters::routes(state), &body, &row.model_id, &[1.0]).await;
}
#[rstest]
#[case::installed("huggingface/a/b")]
#[case::rejected_adapter("openai/embed")]
#[tokio::test]
async fn adapter_groups_include_team_names_and_exclude_unrelated_models(#[case] model: &str) {
    let kept = format!("model: {model}, mock_response: [1]");
    let team = "team_id: red, team_public_model_name: served";
    let info = format!("{team}, id: private");
    let state = adapters::paired([REJECTED_HUB, &kept], [team, &info]);
    let key = caller_through_key_stage(r#"{"team_id":"red"}"#);
    let router = adapters::routes(Arc::new(state)).layer(Extension(key));
    let body = r#"{"model":"served","input":"hello"}"#;
    assert_mock(router.clone(), body, "private", &[1.0]).await;
    let missing = body.replace("served", "unrelated");
    let _answer = post(router, &missing, StatusCode::BAD_REQUEST).await;
}
#[tokio::test]
async fn invalid_installed_embedding_retains_its_typed_cause() {
    let state = installed_hub(", timeout: private-value");
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let result = resolve(&state, &catalog.models[0]);
    assert!(
        matches!(result, Err(RowError::Section(error)) if matches!(*error, ConfigError::InvalidFloat { .. }))
    );
    let router = adapters::routes(state);
    let body = post(router, adapters::TEXT, StatusCode::INTERNAL_SERVER_ERROR).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    let expected = "the embedding deployment could not be decoded";
    assert_eq!(reply.error.message, expected);
}
#[rstest]
#[case::generated("")]
#[case::declared("id: declared")]
#[tokio::test]
async fn admitted_openai_keeps_its_mock_and_weight(#[case] info: &str) {
    let rows = [
        "model: openai/embed, weight: 1, top_p: 0.7, mock_response: [9]",
        "model: huggingface/org/embed, mock_response: [1]",
    ];
    let state = Arc::new(adapters::paired(rows, [info, ""]));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let id = catalog.models[0].id().unwrap();
    let router = adapters::routes(state);
    assert_mock(router.clone(), adapters::TEXT, id, &[9.0]).await;
    let scoped = catalog.models[1].id().unwrap();
    let saved = router.layer(Extension(weighted("emb", scoped)));
    assert_mock(saved, adapters::TEXT, scoped, &[1.0]).await;
}

const REJECTED_OPENAI: &str =
    "model: openai/embed, weight: 1, tag_regex: ['('], mock_response: [9]";
const REJECTED_HUB: &str =
    "model: huggingface/a/b, weight: 1, tag_regex: ['('], mock_response: [9]";
const RESERVED: &str = "access_windows: [{start: '00:00', end: '12:00', timezone: UTC, team_ids: [blue]}, {start: '12:00', end: '00:00', timezone: UTC, team_ids: [blue]}]";
const HUB: &str = "model: huggingface/a/b, weight: 1, mock_response: [9]";
#[rstest]
#[case::skipped_openai(REJECTED_OPENAI, "")]
#[case::skipped_embedding(REJECTED_HUB, "")]
#[case::access_group(HUB, "access_groups: [other]")]
#[case::blocked(HUB, "blocked: true, access_groups: [allowed]")]
#[case::reserved(HUB, &format!("{RESERVED}, access_groups: [allowed]"))]
#[tokio::test]
async fn only_eligible_embeddings_receive_weight(#[case] denied: &str, #[case] info: &str) {
    let rows = [denied, "model: huggingface/a/b, mock_response: [1]"];
    let state = adapters::paired(rows, [info, "id: kept, access_groups: [allowed]"]);
    let key = caller_through_key_stage(r#"{"models":["allowed"],"team_id":"red"}"#);
    let router = adapters::routes(Arc::new(state)).layer(Extension(key));
    assert_mock(router, adapters::TEXT, "kept", &[1.0]).await;
}
fn with_refresh(state: Arc<ServerState>, port: Arc<dyn ModelReadThrough>) -> Router {
    let chat = Arc::clone(&state.executor);
    embedding_routes(chat, None, Some(port), state.embedding_runtimes()).layer(Extension(state))
}
#[rstest]
#[case::exact("emb", "emb")]
#[case::wildcard("huggingface/*", "huggingface/org/embed")]
#[tokio::test]
async fn blocked_model_skips_refresh(#[case] group: &str, #[case] model: &str) {
    let list = format!(
        "- model_name: '{group}'\n  model_info: {{blocked: true}}\n  litellm_params: {{{HUB}}}"
    );
    let request = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let state = installed(&list, &list);
    let (_, error) = alerted_refusal(state, &request, StatusCode::FORBIDDEN).await;
    assert_eq!(error.error_type, "permission_error");
    assert_eq!(error.code, "403");
}
#[tokio::test]
async fn reserved_model_keeps_call_id() {
    let mut state = adapters::paired([HUB; 2], [RESERVED; 2]);
    let settings = &mut state.config.sections.error_body_call_id;
    settings.include_call_id_in_error_body = true;
    let status = StatusCode::BAD_REQUEST;
    let (headers, error) = alerted_refusal(Arc::new(state), adapters::TEXT, status).await;
    assert_eq!(headers["x-litellm-call-id"], error.litellm_call_id.unwrap());
    let prefix = "Deployment emb is reserved for another team until ";
    assert!(error.message.starts_with(prefix));
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.code, "400");
}
type Refusal = (HeaderMap, ErrorFields);
async fn alerted_refusal(server: Arc<ServerState>, body: &str, status: StatusCode) -> Refusal {
    let logging = &server.shared.proxy_logging;
    configure(logging, vec![AlertType::LlmExceptions]);
    install(&server).unwrap();
    install_translations(logging, translation_registry(&server).unwrap()).unwrap();
    install_hooks(&server).await.unwrap();
    let failures = record_failures(&server);
    let (port, asked) = recorder(true);
    let router = with_refresh(Arc::clone(&server), port);
    let (headers, bytes) = exchange(router, body, status).await;
    assert_eq!(headers["x-litellm-version"], env!("CARGO_PKG_VERSION"));
    assert!(asked().is_empty());
    let ErrorEnvelope { error } = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error.param, None);
    assert!(error.provider_specific_fields.is_none());
    let ports = &server.virtual_key_auth.central_ports;
    let alerts = ports.installed_alerts().unwrap();
    assert!(alerts.tasks.close());
    alerts.tasks.wait().await;
    let sent = queued(logging);
    assert!(
        matches!(sent.as_slice(), [(AlertType::LlmExceptions, text)] if text.contains(&error.message))
    );
    assert!(failures.call_ids().is_empty());
    (headers, error)
}
thread_local! {
    static SECONDS: Cell<u64> = const { Cell::new(43_199) };
}
struct Refresh(Arc<ProxyRouter>, Arc<DeploymentCatalog>);
#[async_trait]
impl ModelReadThrough for Refresh {
    async fn attempt_model(&self, model: &str) -> bool {
        assert_eq!(model, "emb");
        SECONDS.set(43_200);
        *self.0.catalog.write().unwrap() = Arc::clone(&self.1);
        true
    }
}
#[tokio::test]
async fn refresh_crosses_window_start() {
    let window =
        "access_windows: [{start: '12:00', end: '13:00', timezone: UTC, team_ids: [blue]}]";
    let mut state = adapters::paired([HUB; 2], [window; 2]);
    Arc::get_mut(&mut state.executor).unwrap().clock = || SECONDS.get();
    let router = state.shared.router.get().unwrap();
    let rows = mem::take(&mut *router.catalog.write().unwrap());
    let app = with_refresh(Arc::new(state), Arc::new(Refresh(router, rows)));
    let body = post(app, adapters::TEXT, StatusCode::BAD_REQUEST).await;
    assert_eq!(SECONDS.get(), 43_200);
    let reply: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    let expected = "Deployment emb is reserved for another team until 13:00 UTC";
    assert_eq!(reply.error.message, expected);
}
#[tokio::test]
async fn skipped_group_stays_absent_on_read_through() {
    let state = Arc::new(adapters::paired([REJECTED_HUB; 2], [""; 2]));
    let (port, asked) = recorder(true);
    let router = with_refresh(state, port);
    let answer = post(router, adapters::TEXT, StatusCode::BAD_REQUEST).await;
    assert_eq!(asked(), ["emb"]);
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("emb"));
}

const STRICT: &str = "litellm_settings: {ssl_verify: false}
model_list:
- model_name: emb
  litellm_params: {model: huggingface/org/embed, ssl_verify: true}";
#[tokio::test]
async fn embedding_reuses_the_startup_client_pool() {
    let config = config_for(STRICT);
    let mut file = NamedTempFile::new().unwrap();
    let params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    let cert = params.self_signed(&KeyPair::generate().unwrap()).unwrap();
    file.write_all(cert.pem().as_bytes()).unwrap();
    let path = file.path().display().to_string();
    let environment = BTreeMap::from([("SSL_CERT_FILE".to_owned(), path)]);
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let (_, shared) = executor_and_shared(&config, environment, None);
    let state = ServerState::new(&config, Arc::new(chat), Arc::new(shared));
    file.close().unwrap();
    let verified = pooled(&state, true).await.unwrap();
    assert!(state.executor.client.tracker.close());
    assert!(verified.tracker.is_closed());
}
fn missing_ca(source: &str) -> Result<ChatExecutor, ChatSetupError> {
    let folder = tempdir().unwrap();
    let missing = folder.path().join("missing.pem").display().to_string();
    let environment = BTreeMap::from([("SSL_CERT_FILE".to_owned(), missing)]);
    chat_executor(&config_for(source), &environment, StdRng::seed_from_u64(1))
}
#[test]
fn unused_ca_does_not_block_chat() {
    let config = "litellm_settings: {ssl_verify: false}\nmodel_list:\n- model_name: chat\n  litellm_params: {model: openai/gpt-4}";
    missing_ca(config).unwrap();
}
#[tokio::test]
async fn installed_verification_requires_the_missing_ca_before_dispatch() {
    let source = STRICT.replace(", ssl_verify: true", "");
    let config = config_for(&source);
    let folder = tempdir().unwrap();
    let path = folder.path().join("missing.pem").display().to_string();
    let state = state_in(
        &config,
        BTreeMap::from([("SSL_CERT_FILE".to_owned(), path)]),
    );
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb
  litellm_params: {{model: huggingface/a/b, ssl_verify: true, api_key: own, api_base: http://{}}}",
        upstream.address
    );
    let entries = serde_saphyr::from_str(&list).unwrap();
    assert!(state.shared.router.install(router_over(&config, entries)));
    let body = r#"{"model":"emb","input":"hello","input_type":"feature-extraction"}"#;
    let app = adapters::routes(state);
    let _error = post(app, body, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}
#[test]
fn embedding_ca_read_error_stays_typed_at_startup() {
    assert!(matches!(missing_ca(STRICT), Err(ChatSetupError::Client {
        source: PoolError::Client(TlsError::ReadCa(source))
    }) if source.kind() == ErrorKind::NotFound));
}
#[derive(serde::Deserialize)]
struct ErrorFields {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
    provider_specific_fields: Option<RouterFields>,
    litellm_call_id: Option<String>,
}
#[test]
fn embedding_failure_returns_bad_request() {
    let error = EmbeddingError::Body {
        source: serde_json::from_str::<String>("not-json").expect_err("invalid JSON"),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let route = route_error(&error, &redactor);
    let response = render(route, "embedding-test", None, None);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()["x-litellm-call-id"], "embedding-test");
}
#[tokio::test]
async fn embedding_provider_failure_preserves_message() {
    let error = EmbeddingError::Provider {
        response: Box::new(UpstreamResponse {
            status: 429,
            headers: HeaderMap::new(),
            body: br#"{"error":{"message":"upstream bad","type":"requests","param":"input"}}"#
                .to_vec(),
        }),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let route = route_error(&error, &redactor);
    let response = render(route, "embedding-provider", None, None);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(body.windows(12).any(|window| window == b"upstream bad"));
    let parsed: ErrorEnvelope = serde_json::from_slice(&body).expect("error JSON");
    assert_eq!(parsed.error.error_type, "throttling_error");
    assert_eq!(parsed.error.param, None);
}
#[rstest::rstest]
#[case::plain("/embeddings")]
#[case::versioned("/v1/embeddings")]
#[case::engines("/engines/embed/embeddings")]
#[case::deployments("/openai/deployments/embed/embeddings")]
#[tokio::test]
async fn embedding_route_rejects_malformed_body(#[case] path: &str) {
    let executor = executor_for("model_list:\n");
    let request = embedding_request(path, "not-json");
    let response = embedding_router(Arc::new(executor), None, None)
        .oneshot(request)
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
#[rstest::rstest]
#[case::invalid(400, "invalid_request_error", 400, "invalid_request_error", None)]
#[case::rate_limit(429, "requests", 429, "throttling_error", None)]
#[case::model_missing_keeps_the_upstream_status(
    400,
    "invalid_request_error model_not_found",
    400,
    "invalid_request_error",
    None
)]
#[case::custom_type(400, "provider_custom", 400, "invalid_request_error", None)]
#[case::authentication(401, "invalid_api_key", 401, "authentication_error", None)]
#[case::timeout_preamble(500, "Request timed out", 408, "invalid_request_error", None)]
#[tokio::test]
async fn embedding_error_classification(
    #[case] status: u16,
    #[case] provider_type: &str,
    #[case] expected_status: u16,
    #[case] expected_type: &str,
    #[case] expected_param: Option<&str>,
) {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", "provider-call".parse().expect("header"));
    let error = EmbeddingError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers,
            body: format!(
                r#"{{"error":{{"message":"failed","type":"{provider_type}","param":"input"}}}}"#
            )
            .into_bytes(),
        }),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let response = render(
        route_error(&error, &redactor),
        "embedding-error",
        None,
        None,
    );
    assert_eq!(response.status().as_u16(), expected_status);
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "provider-call"
    );
    let body = to_bytes(response.into_body(), 4096).await.expect("body");
    let envelope: ErrorEnvelope = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(envelope.error.error_type, expected_type);
    assert_eq!(envelope.error.param.as_deref(), expected_param);
}
#[derive(serde::Deserialize)]
struct MockEmbeddingReply {
    model: String,
    object: String,
    data: Vec<MockEmbeddingData>,
    usage: MockEmbeddingUsage,
}
#[derive(serde::Deserialize)]
struct MockEmbeddingData {
    object: String,
    embedding: Vec<f64>,
    index: u32,
}
#[derive(serde::Deserialize)]
struct MockEmbeddingUsage {
    #[serde(rename = "prompt_tokens")]
    prompt: u64,
    #[serde(rename = "completion_tokens")]
    completion: u64,
    #[serde(rename = "total_tokens")]
    total: u64,
}
#[tokio::test]
async fn mock_calls_behavior_tests_behavior() {
    let executor = executor_for(
        "model_list:\n  - {model_name: embed, litellm_params: {model: openai/embed, api_base: 'http://127.0.0.1:1', timeout: 0.1, mock_response: [0.1, 0.2]}}\n",
    );
    let router = embedding_router(Arc::new(executor), None, None);
    let input = r#"{"model":"embed","input":"hello"}"#;
    let body = post(router, input, StatusCode::OK).await;
    let reply: MockEmbeddingReply = serde_json::from_slice(&body).expect("reply");
    assert_eq!(reply.model, "embed");
    assert_eq!(reply.object, "list");
    let record = reply.data.first().expect("embedding");
    assert_eq!(record.object, "embedding");
    assert_eq!(record.embedding, vec![0.1_f64, 0.2_f64]);
    assert_eq!(record.index, 0);
    assert_eq!(reply.usage.prompt, 10);
    assert_eq!(reply.usage.completion, 0);
    assert_eq!(reply.usage.total, 0);
}
#[rstest::rstest]
#[case::mock_deployment(true)]
#[case::plain_deployment(false)]
#[tokio::test]
async fn a_mock_testing_param_is_rejected_on_embeddings(#[case] mocked: bool) {
    let source = [
        "model_list:\n  - {model_name: embed, litellm_params: {model: openai/embed, api_base: 'http://127.0.0.1:1', api_key: k",
        if mocked { ", mock_response: [0.1]" } else { "" },
        "}}\n",
    ]
    .concat();
    let executor = executor_for(&source);
    let router = embedding_router(Arc::new(executor), None, None);
    let input = r#"{"model":"embed","input":"hello","mock_timeout":true}"#;
    let body = post(router, input, StatusCode::BAD_REQUEST).await;
    let envelope: ErrorEnvelope = serde_json::from_slice(&body).expect("error JSON");
    assert_eq!(envelope.error.error_type, "invalid_request_error");
    assert_eq!(envelope.error.code, "400");
}
fn mocked_router() -> Router {
    let executor = executor_for(
        "model_list:\n  - {model_name: emb, litellm_params: {model: openai/text-embedding-3-small, api_base: 'http://127.0.0.1:1', mock_response: [0.1]}}\n",
    );
    embedding_router(Arc::new(executor), None, None)
}
async fn path_mock_model(input: &'static str) -> String {
    let request = embedding_request("/openai/deployments/emb/embeddings", input);
    let response = mocked_router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192).await.expect("body");
    let reply: MockEmbeddingReply = serde_json::from_slice(&body).expect("reply");
    reply.model
}
#[tokio::test]
async fn a_mock_embedding_answers_with_the_stripped_model() {
    let model = path_mock_model(r#"{"input":"hello"}"#).await;
    assert_eq!(model, "text-embedding-3-small");
}
#[tokio::test]
async fn a_mock_embedding_answers_with_the_body_model() {
    let model = path_mock_model(r#"{"model":"alias","input":"hello"}"#).await;
    assert_eq!(model, "alias");
}
#[rstest]
#[case::not_built(
    DispatchError::NotBuilt { entry: "embedding" },
    "the embedding call could not be dispatched"
)]
#[case::rejected(
    DispatchError::Rejected {
        status: 429,
        error_type: String::from("rate_limit_error"),
        param: None,
        code: String::from("429"),
        message: String::from("rule said no"),
    },
    "rule said no"
)]
#[tokio::test]
async fn an_undispatchable_embedding_answers_internal_server_error(
    #[case] error: DispatchError,
    #[case] message: &str,
) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let response = render(failed_route(error, &redactor), "call-8", None, None);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply.error.error_type, "internal_server_error");
    assert_eq!(reply.error.code, "500");
    assert_eq!(reply.error.message, message);
}
#[rstest]
#[case::short_id("caller-call-1", true)]
#[case::longest_id(&"a".repeat(256), true)]
#[case::too_long_id(&"a".repeat(257), false)]
#[case::empty_id("", false)]
#[tokio::test]
async fn an_embedding_answer_echoes_the_callers_call_id(#[case] sent: &str, #[case] echoed: bool) {
    let mut request = embedding_request("/embeddings", adapters::TEXT);
    request
        .headers_mut()
        .insert("x-litellm-call-id", sent.parse().unwrap());
    let response = mocked_router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let answered = response.headers().get("x-litellm-call-id").unwrap();
    if echoed {
        assert_eq!(answered, sent);
    } else {
        assert_eq!(answered.len(), 36);
    }
}

const EMBEDDING_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"embed","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
async fn sent_to_provider(body: &str) -> String {
    let service = serve(reply("200 OK", &[], EMBEDDING_ANSWER), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", service.address);
    let source = format!(
        "model_list:\n  - {{model_name: embed, litellm_params: {{model: openai/embed, api_base: '{base}', api_key: k}}}}\n"
    );
    let executor = executor_for(&source);
    let router = embedding_router(Arc::new(executor), None, None);
    let _answer = post(router, body, StatusCode::OK).await;
    let sent = service.finish().unwrap();
    format!("{}{}", sent.head, sent.body)
}
#[tokio::test]
async fn a_stripped_client_mock_field_never_reaches_the_embedding_provider() {
    let sent = sent_to_provider(
        r#"{"model":"embed","input":"hello","mock_response":{"choices":[{"logprobs":null}]},"mock_tool_calls":[{"function":{"arguments":"{}"}}]}"#,
    ).await;
    assert!(!sent.contains("mock_response"), "{sent}");
    assert!(!sent.contains("mock_tool_calls"), "{sent}");
}
#[tokio::test]
async fn router_controls_never_reach_the_embedding_provider() {
    let sent = sent_to_provider(
        r#"{"model":"embed","input":"hello","weights":{"g":{"d":1}},"_router_weights":{"g":{"d":1}},"router_settings_override":{"weights":{}},"keep_field":"kept"}"#,
    ).await;
    assert!(sent.contains("keep_field"), "{sent}");
    assert!(!sent.contains(r#""weights""#), "{sent}");
    assert!(!sent.contains("_router_weights"), "{sent}");
    assert!(!sent.contains("router_settings_override"), "{sent}");
}
#[rstest]
#[case::mismatched_operation(CallError::Mismatched, 500, "internal_server_error")]
#[case::transform_retry(
    CallError::Operation {
        source: OperationError::TransformRetry(TransformRetryError::Attempts { max_attempts: 0 }),
    },
    500,
    "internal_server_error"
)]
#[case::route_error_keeps_its_own_status(
    CallError::Route(EmbeddingError::MissingApiKey),
    401,
    "authentication_error"
)]
#[tokio::test]
async fn provider_framework_tests_behavior(
    #[case] error: CallError<EmbeddingError>,
    #[case] status: u16,
    #[case] error_type: &str,
) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let failure = embedding_port_failure(error).route(&redactor);
    let response = render(failure, "call-7", None, None);
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(response.headers()["x-litellm-call-id"], "call-7");
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply.error.error_type, error_type);
    assert_eq!(reply.error.code, status.to_string());
    assert!(!reply.error.message.is_empty());
}
#[tokio::test]
async fn an_unmocked_embedding_goes_through_the_provider_framework() {
    let executor = executor_for(
        "model_list:\n  - {model_name: emb, litellm_params: {model: nlp_cloud/embed, api_base: 'http://127.0.0.1:1', api_key: k}}\n",
    );
    let azure = Arc::default();
    let request = super::parse_request(adapters::TEXT.as_bytes()).unwrap();
    let row = &executor.deployments[0];
    let direct = embed(&executor, row, &request, &azure, None)
        .await
        .unwrap_err();
    let router = embedding_router(Arc::new(executor), None, None);
    let body = post(router, adapters::TEXT, StatusCode::NOT_IMPLEMENTED).await;
    let envelope: ErrorEnvelope = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(direct.to_string(), envelope.error.message);
    assert_eq!(
        envelope.error.message,
        "betterlite does not serve nlp_cloud embeddings yet"
    );
}

// the embeddings route hands the server's composition to the adapter, so the configured version and the live key reach Azure
#[tokio::test]
async fn azure_embedding_reads_the_key_from_the_live_environment() {
    let service = serve(reply("200 OK", &[], EMBEDDING_ANSWER), Duration::ZERO).unwrap();
    let base = format!("http://{}", service.address);
    let source = format!(
        "litellm_settings:\n  api_base: '{base}'\n  api_version: '2024-06-01'\nmodel_list:\n  - {{model_name: emb, litellm_params: {{model: azure/embed-up}}, model_info: {{id: dep-1}}}}\n"
    );
    let config = config_for(&source);
    let state = state_for(&config);
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("AZURE_API_KEY".to_owned(), "live-key".to_owned());
    let router = embedding_routes(
        Arc::clone(&state.executor),
        None,
        None,
        state.embedding_runtimes(),
    );
    let _answer = post(router, adapters::TEXT, StatusCode::OK).await;
    let sent = service.finish().unwrap().head;
    let lowered = sent.to_lowercase();
    assert!(
        lowered.starts_with("post /openai/deployments/embed-up/embeddings?api-version=2024-06-01 "),
        "{sent}"
    );
    assert!(lowered.contains("api-key: live-key"), "{sent}");
}

struct CountingVertex {
    calls: AtomicUsize,
}
#[async_trait]
impl EmbeddingCall for CountingVertex {
    async fn embed(
        &self,
        _call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(EmbeddingFailure::Mismatched)
    }
}
async fn status_with_vertex(deployment: &str) -> (StatusCode, usize) {
    let yaml = format!("model_list:\n  - {{model_name: emb, litellm_params: {{{deployment}}}}}\n");
    let executor = Arc::new(executor_for(&yaml));
    let vertex = Arc::new(CountingVertex {
        calls: AtomicUsize::new(0),
    });
    let port: Arc<dyn EmbeddingCall> = Arc::<CountingVertex>::clone(&vertex);
    let router = embedding_router(executor, Some(port), None);
    let request = embedding_request("/embeddings", adapters::TEXT);
    let response = router.oneshot(request).await.unwrap();
    (response.status(), vertex.calls.load(Ordering::SeqCst))
}
#[rstest]
#[case::vertex("vertex_ai/text-embedding-004", 1, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::mock(
    "vertex_ai/text-embedding-004, mock_response: [0.1]",
    0,
    StatusCode::OK
)]
#[case::other("nlp_cloud/embed, api_key: k", 0, StatusCode::NOT_IMPLEMENTED)]
#[tokio::test]
async fn only_live_vertex_embeddings_reach_the_vertex_call(
    #[case] model: &str,
    #[case] calls: usize,
    #[case] status: StatusCode,
) {
    let params = format!("model: {model}, api_base: 'http://127.0.0.1:1'");
    assert_eq!(status_with_vertex(&params).await, (status, calls));
}

// The installed vertex call answers the upstream model name, and the route restamps the reply with the model the client sent.
struct ModelingVertex;
#[async_trait]
impl EmbeddingCall for ModelingVertex {
    async fn embed(
        &self,
        _call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        let response = serde_json::from_str(
            r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"text-embedding-004","usage":{"prompt_tokens":1,"total_tokens":1}}"#,
        )
        .expect("a vertex embedding reply");
        Ok(EmbeddingResult {
            response,
            upstream_headers: HeaderMap::new(),
            upstream_time: Duration::ZERO,
        })
    }
}
#[tokio::test]
async fn a_vertex_ai_embedding_answers_the_model_the_client_sent() {
    let executor = executor_for(
        "model_list:\n  - {model_name: emb, litellm_params: {model: vertex_ai/text-embedding-004, api_base: 'http://127.0.0.1:1'}}\n",
    );
    let vertex: Arc<dyn EmbeddingCall> = Arc::new(ModelingVertex);
    let router = embedding_router(Arc::new(executor), Some(vertex), None);
    let body = post(router, adapters::TEXT, StatusCode::OK).await;
    let reply: MockEmbeddingReply = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(reply.model, "emb");
}

struct RecordingReadThrough(bool, Mutex<Vec<String>>);
fn recorder(answer: bool) -> (Arc<dyn ModelReadThrough>, impl Fn() -> Vec<String>) {
    let log = Arc::new(RecordingReadThrough(answer, Mutex::default()));
    (Arc::<RecordingReadThrough>::clone(&log), move || {
        log.1.lock().unwrap().clone()
    })
}
#[async_trait]
impl ModelReadThrough for RecordingReadThrough {
    async fn attempt_model(&self, model: &str) -> bool {
        self.1.lock().unwrap().push(model.to_owned());
        self.0
    }
}
#[derive(serde::Deserialize)]
struct RouterFields {
    error: String,
}
fn litellm_text(model: &str) -> String {
    format!(
        "/embeddings: Invalid model name passed in model={model}. Call `/v1/models` to view available models for your key."
    )
}
fn embedding_router(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
) -> Router {
    let state = state_for(&config_for("model_list:\n"));
    embedding_routes(executor, vertex, read_through, state.embedding_runtimes())
}
fn embedding_executor() -> Arc<ChatExecutor> {
    let source = "model_list:\n  - model_name: embed-model\n    litellm_params: {model: openai/text-embedding-3-small, api_base: 'http://127.0.0.1:9/v1', api_key: oracle-key}\n";
    Arc::new(executor_for(source))
}
fn config_for(source: &str) -> Config {
    let lookup = BTreeMap::new();
    ConfigLoader { lookup }.load(source).unwrap()
}
fn executor_for(source: &str) -> ChatExecutor {
    let config = config_for(source);
    chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).expect("executor")
}
async fn ask(
    path: &str,
    body: &str,
    read_through: Option<Arc<dyn ModelReadThrough>>,
) -> (StatusCode, ErrorEnvelope) {
    let request = embedding_request(path, body);
    let app = embedding_router(embedding_executor(), None, read_through);
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
    (status, serde_json::from_slice(&bytes).expect("error body"))
}
#[tokio::test]
async fn unknown_model_answers_litellm_text_on_the_v1_path() {
    let (status, reply) = ask("/v1/embeddings", r#"{"model":"nope","input":"hi"}"#, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let text = litellm_text("nope");
    assert_eq!(reply.error.message, text);
    assert_eq!(reply.error.error_type, "invalid_request_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, "400");
    assert_eq!(reply.error.provider_specific_fields.unwrap().error, text);
}
#[tokio::test]
async fn unknown_model_answers_litellm_text_on_an_engines_path() {
    let (status, reply) = ask(
        "/engines/nope/embeddings",
        r#"{"model":"body-model","input":"hi"}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.error.message, litellm_text("nope"));
}
#[rstest]
#[case::retry(true)]
#[case::declined(false)]
#[tokio::test]
async fn unknown_model_asks_read_through_once(#[case] retry: bool) {
    let (port, asked) = recorder(retry);
    let body = r#"{"model":"nope","input":"hi"}"#;
    let (status, reply) = ask("/v1/embeddings", body, Some(port)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.error.message, litellm_text("nope"));
    assert_eq!(asked(), ["nope"]);
}
#[tokio::test]
async fn unknown_model_without_a_model_never_asks_the_read_through() {
    let (port, asked) = recorder(true);
    let (status, reply) = ask("/v1/embeddings", r#"{"input":"hi"}"#, Some(port)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.error.message, litellm_text("None"));
    assert!(asked().is_empty());
}
#[tokio::test]
async fn unknown_model_redacts_a_key_like_model() {
    let (status, reply) = ask(
        "/v1/embeddings",
        r#"{"model":"Bearer sk-secretsecretsecretsecret","input":"hi"}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let repeated = reply.error.provider_specific_fields.unwrap();
    assert_eq!(repeated.error, reply.error.message);
    assert!(!reply.error.message.contains("sk-secretsecretsecretsecret"));
}
mod adapters;
fn embedding_request(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}
async fn exchange(router: Router, body: &str, expected: StatusCode) -> (HeaderMap, Vec<u8>) {
    let request = embedding_request("/v1/embeddings", body);
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 0x0100_0000).await.unwrap();
    assert_eq!(status, expected, "{bytes:?}");
    (headers, bytes.to_vec())
}
async fn post(router: Router, body: &str, expected: StatusCode) -> Vec<u8> {
    let (_, bytes) = exchange(router, body, expected).await;
    bytes
}
mod call_hooks;
mod custom_providers;
mod deployment_defaults;
mod regional;
mod routing;
mod subscription;
mod success_log;

// The handler fills this response in place, without importing the SDK's native extension.
const HANDLER_RESPONSE: &CStr = c"class EmbeddingResponse:
    def model_dump(self):
        usage = {'prompt_tokens': 1, 'total_tokens': 1}
        return {'object': 'list', 'data': self.data, 'usage': usage}
";

#![cfg(test)]

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tokio::sync::OnceCell;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_routing_ids::RoutingIdType;
use betterlite_core::api::file_routing_ids::routing::encode_file_id_with_model;
use betterlite_openai::files::records::{FileDeleted, FileKind};
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::file_provider_selection::FileProviderConfig as Provider;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::{parts::RouterParts, router::ProxyRouter};
use futures_util::FutureExt as _;
use rstest::rstest;
use serde::Deserialize;
use tokio::task::yield_now;
use tower::ServiceExt as _;
use tracing::{Level, subscriber};

use super::native::native_name;
use super::reply;
use super::{DeleteState, routes};
use crate::api::batch_create_route::tests::{answer_of, seen_lines, upstream};
use crate::api::batch_read_routes::tests::{deployment, openai_fallback};
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::request_intake::IntakeFailure;
use crate::app::inference::pre_call::pre_call_step;
use crate::auth_context::testing::caller_through_key_stage;
use crate::failure_hook::ports::RequestStatus;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

mod azure;
mod family;
mod oidc;
mod storage;
mod studio;

pub(super) const OK: &str = r#"{"id":"f","object":"file","deleted":true}"#;
const MASTER: &str = "Bearer sk-test";
const GENERAL_SETTINGS: &str = "general_settings: {master_key: sk-test}\n";
const LEGACY: &str = "bGl0ZWxsbV9wcm94eTpm";

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<ModelEntry>,
}

fn gateway_in(settings: &str, environment: BTreeMap<String, String>) -> Arc<ServerState> {
    let source = format!("{GENERAL_SETTINGS}{settings}");
    let state = load_gateway(&source, environment);
    if !state.config.model_list.is_empty() {
        install_router(&state, source);
    }
    state
}

fn load_gateway(source: &str, environment: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    state_in(&config, environment)
}

fn install_router(state: &ServerState, source: String) {
    let shared = &state.shared;
    // the test gateway holds no manager, so the environment read answers at once
    let construction = RouterConstruction::read(&shared.live_secrets.lookup, &shared.environment)
        .now_or_never()
        .expect("the environment read answers at once");
    let mut parts = RouterParts::from_config(&state.config, false, construction);
    // Startup supplies resolved model entries, including the provider-specific credential fields.
    let resolved = shared
        .environment
        .iter()
        .fold(source, |yaml, (key, value)| {
            yaml.replace(&format!("os.environ/{key}"), value)
        });
    let deployments: Deployments = serde_saphyr::from_str(&resolved).unwrap();
    parts.entries = deployments.model_list;
    assert!(shared.router.install(ProxyRouter::build(parts).unwrap()));
}

pub(super) fn gateway(settings: &str) -> (Arc<ServerState>, Arc<RecordingProxyHooks>) {
    let state = gateway_in(settings, BTreeMap::new());
    let hooks = Arc::new(RecordingProxyHooks::default());
    let service = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, service);
    (state, hooks)
}

fn delete(path: &str) -> Request<Body> {
    Request::delete(path)
        .header("authorization", MASTER)
        .body(Body::empty())
        .unwrap()
}

#[rstest]
#[case::short("/files/f", "f")]
#[case::version("/v1/files/f", "f")]
#[case::provider("/openai/v1/files/f", "f")]
#[case::nested("/files/a/b", "a%2Fb")]
#[case::suffix("/files/f/content", "f%2Fcontent")]
#[case::cloud("/files/s3://bucket/key", "s3:%2F%2Fbucket%2Fkey")]
#[tokio::test]
async fn delete_aliases_and_family(#[case] path: &str, #[case] id: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (server, hooks) = gateway(&openai_fallback(&base));
    let app = router(server, Router::new(), Router::new());
    let response = app.oneshot(delete(path)).await.unwrap();
    assert!(response.headers().contains_key("x-litellm-version"));
    assert!(!response.headers().contains_key("x-litellm-model-id"));
    assert!(!response.headers().contains_key("x-litellm-model-api-base"));
    assert!(!response.headers().contains_key("x-litellm-cache-key"));
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::from_str::<JsonValue>(OK).unwrap());
    assert_eq!(
        seen_lines(&seen),
        [format!("DELETE /v1/files/{id} Bearer sk-env")]
    );
    assert_eq!(hooks.calls().successes, 0);
    assert_eq!(hooks.calls().failures, 0);
}

#[rstest]
#[case::embedded("file-bGl0ZWxsbTpmO21vZGVsLG0", "f")]
#[case::query("f?model=m", "f")]
#[case::legacy("bGl0ZWxsbV9wcm94eTpm?model=m", LEGACY)]
#[tokio::test]
async fn delete_credential_routing(#[case] id: &str, #[case] original: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (server, _) = gateway(&deployment("m", "d", &base));
    let app = router(server, Router::new(), Router::new());
    let response = app
        .oneshot(delete(&format!("/azure/v1/files/{id}")))
        .await
        .unwrap();
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.get("id").unwrap(), "f");
    assert_eq!(
        seen_lines(&seen),
        [format!("DELETE /v1/files/{original} Bearer sk-batch-read")]
    );
}

#[rstest]
#[case::path("/openai/v1/files/f", "azure", "azure")]
#[case::header("/files/f?custom_llm_provider=azure", "openai", "azure")]
#[case::query("/files/f?custom_llm_provider=openai", "", "azure")]
#[case::body("/files/f?custom_llm_provider=", "", "openai")]
#[case::default("/files/f?custom_llm_provider=", "", "")]
#[tokio::test]
async fn provider_precedence(#[case] path: &str, #[case] header: &str, #[case] provider: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, _) = gateway(&deployment("m", "d", &base));
    let request = Request::delete(path)
        .header("authorization", MASTER)
        .header("content-type", "application/json")
        .header("custom-llm-provider", header)
        .body(Body::from(format!(
            r#"{{"custom_llm_provider":"{provider}","file_id":"ignored"}}"#
        )))
        .unwrap();
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen_lines(&seen),
        ["DELETE /v1/files/f Bearer sk-batch-read"]
    );
}

#[tokio::test]
async fn body_selects_nondefault_provider() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, _) = gateway(&openai_fallback(&base));
    let request = Request::delete("/files/f?custom_llm_provider=")
        .header("authorization", MASTER)
        .header("custom-llm-provider", "")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"custom_llm_provider":"manus"}"#))
        .unwrap();
    let app = router(state, Router::new(), Router::new());
    let (status, record) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record.get("id").unwrap(), "f");
    // Manus uses API_KEY and leaves Authorization unset.
    assert_eq!(seen_lines(&seen), ["DELETE /v1/files/f "]);
}

#[tokio::test]
async fn manus_checks_status_before_decoding() {
    let (base, seen, _tasks) = upstream(StatusCode::NOT_FOUND, OK).await;
    let (state, hooks) = gateway(&openai_fallback(&base));
    let app = router(state, Router::new(), Router::new());
    let request = delete("/manus/v1/files/f");
    let (status, record) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{record}");
    assert_eq!(record.pointer("/error/code").unwrap(), "404");
    assert_eq!(seen_lines(&seen), ["DELETE /v1/files/f "]);
    assert_eq!(hooks.calls().failures, 1);
}

#[rstest]
#[case::cloud("gs://bucket/key", false, 403)]
#[case::required("s3://bucket/key", true, 400)]
#[case::required_managed(LEGACY, true, 500)]
#[case::missing_hook(LEGACY, false, 500)]
#[tokio::test]
async fn delete_managed_gate(#[case] id: &str, #[case] required: bool, #[case] status: u16) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, hooks) = gateway(&format!(
        "{}  require_managed_files: {required}\n",
        openai_fallback(&base)
    ));
    let mut request = delete(&format!("/files/{id}"));
    request.extensions_mut().insert(caller_through_key_stage(
        r#"{"user_role":"proxy_admin_viewer","api_key":"sk-viewer"}"#,
    ));
    let response = routes(DeleteState {
        azure: OnceCell::new(),
        step: pre_call_step(&state),
        server: state,
    })
    .oneshot(request)
    .await
    .unwrap();
    let (code, body) = answer_of(response).await;
    assert_eq!(code.as_u16(), status, "{body}");
    assert!(body.pointer("/error/param").unwrap().is_null());
    assert_eq!(body.pointer("/error/code").unwrap(), &status.to_string());
    assert_eq!(hooks.calls().failures, 1);
    if required || status == 403 {
        assert_eq!(hooks.calls().pre_calls, 0);
    }
    assert!(seen_lines(&seen).is_empty());
}

#[tokio::test]
async fn forbidden_encoded_model() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, _) = gateway(&deployment("m", "d", &base));
    let encoded = encode_file_id_with_model("f", "m", RoutingIdType::File);
    let mut request = delete(&format!("/files/{encoded}"));
    request.extensions_mut().insert(caller_through_key_stage(
        r#"{"api_key":"sk-team","models":["other"]}"#,
    ));
    let response = routes(DeleteState {
        azure: OnceCell::new(),
        step: pre_call_step(&state),
        server: state,
    })
    .oneshot(request)
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(seen_lines(&seen).is_empty());
}

#[tokio::test]
async fn delete_status_headers_and_failures() {
    let (state, hooks) = gateway("");
    let writer = Arc::new(RecordingStatusWriter::default());
    let recorder = Arc::clone(&writer);
    install_request_status_writer(&state.shared.proxy_logging, recorder);
    let auth = caller_through_key_stage(r#"{"api_key":"sk-team"}"#);
    let key = auth.principal.source_key.0.as_ref().unwrap();
    let file = FileDeleted {
        id: "f".to_owned(),
        object: FileKind::File,
        deleted: false,
    };
    let hidden = serde_json::from_str(
        r#"{"model_id":"d","cache_key":"c","api_base":"https://mock.test/v1?secret=x"}"#,
    )
    .unwrap();
    let response = reply::success(&state, key, &Object::new(), file, &hidden).unwrap();
    let headers = response.headers();
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "d");
    assert_eq!(headers.get("x-litellm-cache-key").unwrap(), "c");
    assert_eq!(
        headers.get("x-litellm-model-api-base").unwrap(),
        "https://mock.test/v1"
    );
    assert_eq!(answer_of(response).await.1.get("deleted").unwrap(), false);
    yield_now().await;
    assert_eq!(writer.statuses(), [(String::new(), RequestStatus::Success)]);
    assert_eq!(hooks.calls().successes, 0);
}

#[rstest]
#[case::absent("{}", 500, None)]
#[case::none(r#"{"error":{"message":"missing","param":"None"}}"#, 404, None)]
#[case::missing(r#"{"error":{"message":"missing","type":"invalid_request_error","param":"file_id","code":"other"}}"#,404,Some("file_id"))]
#[tokio::test]
async fn provider_failure(
    #[case] upstream_body: &'static str,
    #[case] expected: u16,
    #[case] param: Option<&str>,
) {
    let remote = if expected == 500 {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    let (base, seen, _tasks) = upstream(remote, upstream_body).await;
    let (state, hooks) = gateway(&openai_fallback(&base));
    let app = router(state, Router::new(), Router::new());
    let (status, body) = answer_of(app.oneshot(delete("/files/f")).await.unwrap()).await;
    assert_eq!(status.as_u16(), expected, "{body}");
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::from(param)));
    assert_eq!(body.pointer("/error/code").unwrap(), &expected.to_string());
    if expected == 404 {
        assert_eq!(
            body.pointer("/error/type").unwrap(),
            "invalid_request_error"
        );
        assert_eq!(body.pointer("/error/message").unwrap(), "missing");
    } else {
        assert_eq!(
            body.pointer("/error/type").unwrap(),
            "internal_server_error"
        );
    }
    assert_eq!(seen_lines(&seen).len(), 1);
    assert_eq!(hooks.calls().failures, 1);
}

#[rstest]
#[case::xai("xai/grok-3")]
#[case::mistral("mistral/mistral-small-latest")]
#[tokio::test]
async fn native_file_delete(#[case] model: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let settings =
        deployment("m", "d", base.trim_end_matches("/v1")).replace("openai/gpt-4o", model);
    let (state, _) = gateway(&settings);
    let app = router(state, Router::new(), Router::new());
    let (status, body) = answer_of(app.oneshot(delete("/files/a/b?model=m")).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::from_str::<JsonValue>(OK).unwrap());
    assert_eq!(
        seen_lines(&seen),
        ["DELETE /v1/files/a%2Fb Bearer sk-batch-read"]
    );
}

#[rstest]
#[case::xai("xai/grok-3")]
#[case::mistral("mistral/mistral-small-latest")]
#[tokio::test]
async fn native_delete_not_found(#[case] model: &str) {
    let missing = r#"{"error":{"message":"missing","type":"other","param":"file_id"}}"#;
    let (base, seen, _tasks) = upstream(StatusCode::NOT_FOUND, missing).await;
    let settings =
        deployment("m", "d", base.trim_end_matches("/v1")).replace("openai/gpt-4o", model);
    let (state, hooks) = gateway(&settings);
    let app = router(state, Router::new(), Router::new());
    let (status, body) = answer_of(app.oneshot(delete("/files/f?model=m")).await.unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body.pointer("/error/message").unwrap(), missing);
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert!(body.pointer("/error/param").unwrap().is_null());
    assert_eq!(body.pointer("/error/code").unwrap(), "404");
    assert_eq!(
        seen_lines(&seen),
        ["DELETE /v1/files/f Bearer sk-batch-read"]
    );
    assert_eq!(hooks.calls().failures, 1);
}

#[tokio::test]
async fn deleted_false_still_succeeds() {
    let (base, seen, _tasks) = upstream(
        StatusCode::OK,
        r#"{"id":"f","object":"file","deleted":false}"#,
    )
    .await;
    let (state, hooks) = gateway(&openai_fallback(&base));
    let app = router(state, Router::new(), Router::new());
    let (status, body) = answer_of(app.oneshot(delete("/files/f")).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.get("deleted").unwrap(), false);
    assert_eq!(seen_lines(&seen).len(), 1);
    assert_eq!(hooks.calls().successes, 0);
}

#[tokio::test]
async fn missing_auth_stops_before_hooks() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, hooks) = gateway(&openai_fallback(&base));
    let app = router(state, Router::new(), Router::new());
    let request = Request::delete("/files/f").body(Body::empty()).unwrap();
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body.pointer("/error/type").unwrap(), "auth_error");
    assert_eq!(body.pointer("/error/param").unwrap(), "None");
    assert_eq!(body.pointer("/error/code").unwrap(), "401");
    assert_eq!(
        body.pointer("/error/message").unwrap(),
        "Authentication Error, No api key passed in."
    );
    assert!(seen_lines(&seen).is_empty());
    assert_eq!(hooks.calls().pre_calls, 0);
    assert_eq!(hooks.calls().failures, 0);
}

struct Denied;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Denied {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.route_type, RouteType::FileDelete);
        assert_eq!(input.data.get("file_id").unwrap(), "f");
        Err(PreCallError {
            failure: PreCallFailure::Http {
                status: 403,
                detail: JsonValue::from("denied"),
            },
            data: input.data,
        })
    }
}

#[tokio::test]
async fn pre_call_denial_stops_delete() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, hooks) = gateway(&openai_fallback(&base));
    let app = routes(DeleteState {
        azure: OnceCell::new(),
        server: state,
        step: Arc::new(Denied),
    });
    let mut request = delete("/files/f");
    request
        .extensions_mut()
        .insert(caller_through_key_stage(r#"{"api_key":"sk-team"}"#));
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body.pointer("/error/type").unwrap(), "permission_error");
    assert_eq!(body.pointer("/error/message").unwrap(), "denied");
    assert_eq!(hooks.calls().failures, 1);
    assert!(seen_lines(&seen).is_empty());
}

#[tokio::test]
async fn unknown_model_stops_before_delete() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (state, hooks) = gateway(&deployment("m", "d", &base));
    let app = router(state, Router::new(), Router::new());
    let response = app.oneshot(delete("/files/f?model=unknown")).await.unwrap();
    assert!(response.status().is_client_error());
    assert!(seen_lines(&seen).is_empty());
    assert_eq!(hooks.calls().failures, 1);
}

#[test]
fn preparation_failures_preserve_error_fields() {
    let details = TuningError::Http {
        status: 403,
        detail: "denied".to_owned(),
    };
    let exception = reply::pre_call(details);
    assert_eq!(exception.code, "403");
    assert_eq!(exception.error_type, "permission_error");
    assert_eq!(exception.message, "denied");
    let raised = TuningError::Raised {
        class: "Exception",
        status: None,
        message: "gone".to_owned(),
    };
    assert_eq!(reply::pre_call(raised).code, "500");
    let intake = IntakeFailure {
        status: StatusCode::BAD_REQUEST,
        error_type: "invalid_request_error",
        param: Some("file_id".to_owned()),
        message: "bad id".to_owned(),
    };
    let invalid = reply::intake(intake);
    assert_eq!(invalid.param.as_deref(), Some("file_id"));
    assert_eq!(invalid.error_type, "invalid_request_error");
    assert_eq!(invalid.message, "bad id");
    assert_eq!(invalid.code, "400");
}

#[rstest]
#[case::vertex("vertex_ai", "gs://wrong/litellm-vertex-files/f", "gcs_bucket_name")]
#[case::bedrock("bedrock", "s3://wrong/litellm-bedrock-files/f", "s3_bucket_name")]
#[tokio::test]
async fn admin_still_needs_provider_access(
    #[case] provider: &str,
    #[case] id: &str,
    #[case] field: &str,
) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let settings = deployment("m", "d", &base).replace(
        "openai/gpt-4o",
        &format!("{provider}/files\n      {field}: allowed"),
    );
    let (server, hooks) = gateway(&settings);
    let response = router(server, Router::new(), Router::new())
        .oneshot(delete(&format!("/files/{id}?model=m")))
        .await
        .unwrap();
    let (status, error) = answer_of(response).await;
    assert_ne!(status, StatusCode::OK);
    let message = error.pointer("/error/message").unwrap().as_str().unwrap();
    assert!(message.contains("bucket does not match"), "{message}");
    assert!(seen_lines(&seen).is_empty());
    assert_eq!(hooks.calls().failures, 1);
}

#[rstest]
#[case::azure("azure/gpt-4o", "/openai/files/f")]
#[case::anthropic("anthropic/claude-3-haiku", "/v1/files/f")]
#[case::manus("manus/files", "/v1/files/f")]
#[tokio::test]
async fn provider_specific_delete(#[case] model: &str, #[case] path: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let settings = deployment("m", "d", base.trim_end_matches("/v1")).replace(
        "openai/gpt-4o",
        &format!("{model}\n      api_version: '2024-02-01'"),
    );
    let (server, _) = gateway(&settings);
    let response = router(server, Router::new(), Router::new())
        .oneshot(delete("/files/f?model=m"))
        .await
        .unwrap();
    let (status, result) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result.get("id").unwrap(), "f");
    let calls = seen_lines(&seen);
    assert_eq!(calls.len(), 1);
    assert!(
        calls
            .first()
            .unwrap()
            .starts_with(&format!("DELETE {path} "))
    );
}

#[tokio::test]
async fn anthropic_delete_error() {
    let (base, seen, _tasks) = upstream(StatusCode::TOO_MANY_REQUESTS, "try later").await;
    let settings = deployment("m", "d", base.trim_end_matches("/v1"))
        .replace("openai/gpt-4o", "anthropic/claude-3-haiku");
    let (state, hooks) = gateway(&settings);
    let app = router(state, Router::new(), Router::new());
    let request = delete("/files/f?model=m");
    let (status, record) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{record}");
    assert_eq!(record.pointer("/error/code").unwrap(), "429");
    assert_eq!(record.pointer("/error/message").unwrap(), "try later");
    assert_eq!(seen_lines(&seen).len(), 1);
    assert_eq!(hooks.calls().failures, 1);
}

#[tokio::test]
async fn signed_storage_delete() {
    let (base, seen, _tasks) = upstream(StatusCode::NO_CONTENT, "").await;
    let endpoint = base.trim_end_matches("/v1");
    let settings = deployment("m", "d", &base).replace(
        "openai/gpt-4o",
        &format!("bedrock/files\n      s3_endpoint_url: {endpoint}\n      s3_bucket_name: allowed\n      s3_region_name: us-east-1\n      s3_access_key_id: akid\n      s3_secret_access_key: secret"),
    );
    let (server, _) = gateway(&settings);
    let id = "s3://allowed/litellm-bedrock-files/f";
    let app = router(server, Router::new(), Router::new());
    let request = delete(&format!("/files/{id}?model=m"));
    let (status, result) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result.get("id").unwrap(), id);
    assert_eq!(result.get("deleted").unwrap(), true);
    let calls = seen_lines(&seen);
    assert_eq!(calls.len(), 1);
    let line = calls.first().unwrap();
    assert!(
        line.starts_with(
            "DELETE /allowed/litellm-bedrock-files/f AWS4-HMAC-SHA256 Credential=akid/"
        ),
        "{line}"
    );
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("log buffer poisoned"))?
            .write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn recording() -> (Log, subscriber::DefaultGuard) {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    (log, subscriber::set_default(subscriber))
}

fn missing_credential(log: &Log) -> String {
    let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let warning = output
        .lines()
        .find(|line| line.contains("Credential 'missing' not found in credential_list"))
        .unwrap();
    assert!(warning.contains("WARN"));
    assert!(!warning.contains("sk-batch-read"));
    output
}

#[tokio::test]
async fn warn_before_provider_filter() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let mut models = deployment("first", "a", "https://unused.invalid").replace(
        "openai/gpt-4o",
        "azure/gpt-4o\n      litellm_credential_name: missing",
    );
    models.push_str(deployment("second", "b", &base).trim_start_matches("model_list:\n"));
    let (state, _) = gateway(&models);
    let app = router(state, Router::new(), Router::new());
    let (log, _guard) = recording();
    let response = app.oneshot(delete("/openai/v1/files/f")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen_lines(&seen),
        ["DELETE /v1/files/f Bearer sk-batch-read"]
    );
    let output = missing_credential(&log);
    assert!(!output.contains("Deleted file using model: first"));
}

#[tokio::test]
async fn debug_log_names_original_id() {
    let (log, _guard) = recording();
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let models = deployment("m", "d", &base).replace(
        "openai/gpt-4o",
        "openai/gpt-4o\n      litellm_credential_name: missing",
    );
    let (state, _) = gateway(&models);
    let app = router(state, Router::new(), Router::new());
    let id = encode_file_id_with_model("f", "m", RoutingIdType::File);
    let response = app.oneshot(delete(&format!("/files/{id}"))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen_lines(&seen).len(), 1);
    let output = missing_credential(&log);
    assert!(
        output.contains("Deleted file using model: m, original_id: f"),
        "{output}"
    );
}

#[rstest]
#[case::model("/files/f?model=m")]
#[case::provider("/openai/v1/files/f")]
#[tokio::test]
async fn named_delete_credentials(#[case] path: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let models = deployment("m", "d", "http://127.0.0.1:1/v1").replace(
        "openai/gpt-4o",
        "openai/gpt-4o\n      litellm_credential_name: files",
    );
    let (server, _) = gateway(&format!(
        "{models}credential_list:\n  - credential_name: files\n    credential_info: {{}}\n    credential_values: {{api_base: '{base}', api_key: sk-named}}\n"
    ));
    let response = router(server, Router::new(), Router::new())
        .oneshot(delete(path))
        .await
        .unwrap();
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seen_lines(&seen), ["DELETE /v1/files/f Bearer sk-named"]);
}

#[tokio::test]
async fn azure_ad_only_delete() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let models = deployment("m", "d", base.trim_end_matches("/v1"))
        .replace(
            "openai/gpt-4o",
            "azure/gpt-4o\n      api_version: '2024-02-01'",
        )
        .replace("api_key: sk-batch-read", "azure_ad_token: ad-only");
    let (state, _) = gateway(&models);
    let app = router(state, Router::new(), Router::new());
    let (status, body) = answer_of(app.oneshot(delete("/files/f?model=m")).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seen_lines(&seen), ["DELETE /openai/files/f Bearer ad-only"]);
}

#[rstest]
#[case::mistral(Provider::Mistral, Some("mistral"), Some("mistral"))]
#[case::xai(Provider::Xai, Some("xai"), Some("xai"))]
#[case::gemini(Provider::GoogleAiStudio, Some("gemini"), None)]
#[case::vertex(Provider::VertexAi, None, None)]
#[case::bedrock(Provider::Bedrock, None, None)]
#[case::anthropic(Provider::Anthropic, None, None)]
#[case::manus(Provider::Manus, None, None)]
fn native_capabilities(
    #[case] provider: Provider,
    #[case] files: Option<&str>,
    #[case] content: Option<&str>,
) {
    assert_eq!(native_name(provider, false), files);
    assert_eq!(native_name(provider, true), content);
}

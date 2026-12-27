#![cfg(test)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_routing_ids::RoutingIdType;
use betterlite_core::api::file_routing_ids::routing::encode_file_id_with_model;
use betterlite_openai::files::records::{FileDeleted, FileKind};
use betterlite_openai::openai_base_config::Object;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt as _;

use super::reply::{self, Deleted};
use super::{DeleteState, routes};
use crate::api::batch_create_route::tests::{answer_of, routed_state, seen_lines, upstream};
use crate::api::batch_read_routes::tests::{deployment, openai_fallback};
use crate::app::inference::pre_call::pre_call_step;
use crate::auth_context::testing::caller_through_key_stage;
use crate::failure_hook::ports::RequestStatus;
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const OK: &str = r#"{"id":"f","object":"file","deleted":true}"#;
const MASTER: &str = "Bearer sk-test";
const LEGACY: &str = "bGl0ZWxsbV9wcm94eTpm";

fn gateway(settings: &str) -> (Arc<ServerState>, Arc<RecordingProxyHooks>) {
    let source = format!("general_settings: {{master_key: sk-test}}\n{settings}");
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let state = if config.model_list.is_empty() {
        state_for(&config)
    } else {
        routed_state(&config)
    };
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
    let result = Deleted {
        file: FileDeleted {
            id: "f".to_owned(),
            object: FileKind::File,
            deleted: false,
        },
        hidden: serde_json::from_str(
            r#"{"model_id":"d","cache_key":"c","api_base":"https://mock.test/v1?secret=x"}"#,
        )
        .unwrap(),
    };
    let response = reply::success(&state, key, &Object::new(), result).unwrap();
    let headers = response.headers();
    assert_eq!(headers.get("x-litellm-model-id").unwrap(), "d");
    assert_eq!(headers.get("x-litellm-cache-key").unwrap(), "c");
    assert_eq!(
        headers.get("x-litellm-model-api-base").unwrap(),
        "https://mock.test/v1"
    );
    assert_eq!(answer_of(response).await.1.get("deleted").unwrap(), false);
    tokio::task::yield_now().await;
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
    assert!(seen_lines(&seen).is_empty());
    assert_eq!(hooks.calls().failures, 0);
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
mod studio;

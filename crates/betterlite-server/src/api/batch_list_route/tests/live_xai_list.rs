#![cfg(test)]

use super::{
    assert_error_envelope, authenticated_request, configured_route, load_batch_config,
    managed_config, state_for, xai_list_page,
};
use crate::api::batch_list_route::BatchListRouteState;
use crate::api::video_content_remix_routes::tests::captured;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;

const PATH: &str = "/v1/batches?provider=xai&limit=7";
const BASE: &str = "XAI_API_BASE";
const KEY: &str = "XAI_API_KEY";

fn application(reader: &Arc<RecordingReader>, settings: &str) -> Router {
    let source = format!(
        "general_settings: {{master_key: batch-list-test-key}}
model_list:
  - model_name: list-model
    litellm_params: {{model: openai/gpt-4o, api_key: model-key}}
litellm_settings: {settings}"
    );
    let mut config = load_batch_config(&source);
    let identity = &mut config.sections.xai_identity;
    identity.environment_key = Some(SecretString::from("stale"));
    identity.api_base = Some("http://127.0.0.1:9".to_owned());
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let names = Some(vec![BASE.to_owned(), KEY.to_owned()]);
    shared.live_secrets = live_with_reader(Arc::clone(reader), names, Arc::default());
    let server = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let installed = server
        .shared
        .router
        .install_from_config(&config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed, "the config lists models");
    configured_route(server)
}

fn upstream(reader: &RecordingReader, key: &str) -> Serving {
    let page = r#"{"batches":[],"pagination_token":null}"#;
    let response = reply("200 OK", &[("content-type", "application/json")], page);
    let server = serve(response, Duration::ZERO).unwrap();
    let mut answers = reader.answers.lock().unwrap();
    answers.insert(BASE.to_owned(), format!("http://{}/v1///", server.address));
    answers.insert(KEY.to_owned(), key.to_owned());
    server
}

async fn assert_page(app: &Router, server: Serving, body: Body, expected: &str) {
    let request = authenticated_request(PATH).map(|_empty| body);
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = captured(server).await.unwrap();
    assert!(sent.line.starts_with("GET /v1/batches?limit=7 "));
    assert!(sent.head.contains(expected));
}

#[tokio::test]
async fn live_xai_rotates_both_the_base_and_bearer() {
    let reader = Arc::new(RecordingReader::default());
    let app = application(&reader, "{api_key: generic}");
    let first = upstream(&reader, "first");
    assert_page(&app, first, Body::from("{}"), "Bearer first").await;
    let second = upstream(&reader, "second");
    assert_page(&app, second, Body::from("{}"), "Bearer second").await;
    assert_eq!(*reader.reads.lock().unwrap(), [BASE, KEY, BASE, KEY]);
}

#[rstest]
#[case::configured("{}", "{xai_key: loaded}", "Bearer loaded")]
#[case::passed(r#"{"api_key":"passed"}"#, "{xai_key: loaded}", "Bearer passed")]
#[case::passed_alone(r#"{"api_key":"passed"}"#, "{}", "Bearer passed")]
#[tokio::test]
async fn live_xai_a_known_key_skips_the_key_read(
    #[case] body: &'static str,
    #[case] settings: &str,
    #[case] expected: &str,
) {
    let reader = Arc::new(RecordingReader::default());
    let app = application(&reader, settings);
    let server = upstream(&reader, "unused");
    assert_page(&app, server, Body::from(body), expected).await;
    assert_eq!(*reader.reads.lock().unwrap(), [BASE]);
}

#[tokio::test]
async fn live_xai_passed_base_skips_only_the_base_read() {
    let reader = Arc::new(RecordingReader::default());
    // Only a trusted provider call can supply the destination. Auth rejects it in a request body.
    let mut state = BatchListRouteState::new(&state_for(&managed_config()));
    state.secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let server = upstream(&reader, "managed");
    let page = xai_list_page(&state, &server.address.to_string(), None).await;
    assert!(page.data.is_empty());
    let sent = captured(server).await.unwrap();
    assert!(sent.head.contains("Bearer managed"));
    assert_eq!(*reader.reads.lock().unwrap(), [KEY]);
}

#[tokio::test]
async fn live_xai_untrusted_base_is_rejected_before_lookup() {
    let reader = Arc::new(RecordingReader::default());
    let app = application(&reader, "{}");
    let request = authenticated_request(PATH)
        .map(|_empty| Body::from(r#"{"api_base":"https://untrusted.example"}"#));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::missing(None)]
#[case::empty(Some(""))]
#[case::boolean(Some("True"))]
#[tokio::test]
async fn live_xai_missing_key_ignores_startup_and_generic_keys(#[case] answer: Option<&str>) {
    let reader = Arc::new(RecordingReader::default());
    let app = application(&reader, "{api_key: generic}");
    if let Some(value) = answer {
        reader
            .answers
            .lock()
            .unwrap()
            .insert(KEY.to_owned(), value.to_owned());
    }
    let request = authenticated_request(PATH).map(|_empty| Body::from("{}"));
    let response = app.oneshot(request).await.unwrap();
    assert_error_envelope(
        response,
        StatusCode::UNAUTHORIZED,
        "internal_server_error",
        None,
        "401",
    )
    .await;
    assert_eq!(*reader.reads.lock().unwrap(), [BASE, KEY]);
}

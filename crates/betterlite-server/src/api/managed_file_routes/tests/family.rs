#![cfg(test)]

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router, middleware::from_fn, routing::any};
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{
    LEGACY, MASTER, OK, answer_of, delete, deployment, gateway, router, seen_lines, upstream,
};
use crate::api::batch_create_route::tests::Seen;
use crate::api::file_read_route::{PROVIDER_FILE_PATH, PROVIDER_FILES_PATH};
use crate::auth::route_match::stage;
use crate::error_body::json_error;
use crate::state::ServerState;

const FILE: &str = r#"{"id":"f","object":"file","bytes":5,"created_at":1,"filename":"note.txt","purpose":"assistants"}"#;

pub(super) fn upload(provider: &str, purpose: &str) -> Request<Body> {
    let mut request = multipart("/files", &[("purpose", purpose)]);
    request
        .headers_mut()
        .insert("custom-llm-provider", provider.parse().unwrap());
    request
}

fn multipart(path: &str, fields: &[(&str, &str)]) -> Request<Body> {
    let mut parts = fields
        .iter()
        .map(|&(name, value)| MultipartPart {
            name: name.to_owned(),
            file_name: None,
            content_type: None,
            data: value.as_bytes().to_vec(),
        })
        .collect::<Vec<_>>();
    parts.push(MultipartPart {
        name: "file".to_owned(),
        file_name: Some("note.txt".to_owned()),
        content_type: Some("text/plain".to_owned()),
        data: b"hello".to_vec(),
    });
    let bytes = encode("example", &parts).unwrap();
    Request::post(path)
        .header("authorization", MASTER)
        .header("content-type", "multipart/form-data; boundary=example")
        .body(Body::from(bytes))
        .unwrap()
}

pub(super) fn get(path: &str) -> Request<Body> {
    Request::get(path)
        .header("authorization", MASTER)
        .body(Body::empty())
        .unwrap()
}

pub(super) fn file_app(provider: &str, model: &str, base: &str) -> Router {
    let models = deployment("m", "d", base).replace("openai/gpt-4o", model);
    let settings = format!(
        "{models}files_settings:\n  - custom_llm_provider: {provider}\n    api_base: {base}\n    api_key: sk-upload\n"
    );
    let (state, _hooks) = gateway(&settings);
    file_router(state)
}

fn file_router(state: Arc<ServerState>) -> Router {
    let tasks = state.shared.http.tracker.clone();
    router(state, Router::new(), Router::new()).layer(Extension(tasks))
}

#[rstest]
#[case::openai("openai", "openai/gpt-4o", "/v1", "assistants", "assistants")]
#[case::xai("xai", "xai/grok-3", "", "fine-tune", "batch")]
#[case::mistral(
    "mistral",
    "mistral/mistral-small-latest",
    "",
    "fine-tune",
    "fine-tune"
)]
#[tokio::test]
async fn composed_file_lifecycle(
    #[case] name: &str,
    #[case] model: &str,
    #[case] suffix: &str,
    #[case] purpose: &str,
    #[case] projected: &str,
) {
    let json = [("content-type", "application/json")];
    let file = FILE.replace("assistants", purpose);
    let page = format!(
        r#"{{"object":"list","data":[{file}],"has_more":false,"first_id":"f","last_id":"f"}}"#
    );
    let provider = serve_each(vec![
        reply("200 OK", &json, &file),
        reply("200 OK", &json, &file),
        reply("200 OK", &[("content-type", "text/plain")], "hello"),
        reply("200 OK", &json, &page),
        reply("200 OK", &json, OK),
    ])
    .unwrap();
    let base = format!("http://{}{suffix}", provider.address);
    let app = file_app(name, model, &base);
    check_file_actions(app, name, purpose, projected).await;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || provider.finish());
    let requests = tasks.join_next().await.unwrap().unwrap().unwrap();
    let [create, read, content, list, remove] = requests.as_slice() else {
        panic!("expected one call per action")
    };
    assert!(create.line.starts_with("POST /v1/files "));
    assert!(create.body.contains("hello"));
    assert!(read.line.starts_with("GET /v1/files/f "));
    assert!(content.line.starts_with("GET /v1/files/f/content "));
    assert!(list.line.starts_with("GET /v1/files "));
    assert!(remove.line.starts_with("DELETE /v1/files/f "));
}

async fn check_file_actions(app: Router, name: &str, purpose: &str, projected: &str) {
    let (created, record) =
        answer_of(app.clone().oneshot(upload(name, purpose)).await.unwrap()).await;
    assert_eq!(created, StatusCode::OK, "{record}");
    assert_eq!(record.get("id").unwrap(), "f");
    assert_eq!(record.get("purpose").unwrap(), projected);
    let metadata = get(&format!("/v1/files/f?custom_llm_provider={name}"));
    let (retrieved, item) = answer_of(app.clone().oneshot(metadata).await.unwrap()).await;
    assert_eq!(retrieved, StatusCode::OK, "{item}");
    assert_eq!(item.get("filename").unwrap(), "note.txt");
    check_download(&app, name).await;
    check_list_and_delete(app, name, projected).await;
}

async fn check_download(app: &Router, name: &str) {
    let download = app
        .clone()
        .oneshot(get(&format!("/{name}/v1/files/f/content")))
        .await
        .unwrap();
    let status = download.status();
    let content = to_bytes(download.into_body(), 1024).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{content:?}");
    assert_eq!(content, "hello");
}

async fn check_list_and_delete(app: Router, name: &str, projected: &str) {
    let collection = get(&format!("/files?custom_llm_provider={name}"));
    let (listed, files) = answer_of(app.clone().oneshot(collection).await.unwrap()).await;
    assert_eq!(listed, StatusCode::OK, "{files}");
    assert_eq!(files.pointer("/data/0/id").unwrap(), "f");
    assert_eq!(files.pointer("/data/0/purpose").unwrap(), projected);
    let deletion = delete(&format!("/{name}/v1/files/f"));
    let (removed, result) = answer_of(app.oneshot(deletion).await.unwrap()).await;
    assert_eq!(removed, StatusCode::OK, "{result}");
    assert_eq!(result.get("deleted").unwrap(), true);
}

#[rstest]
#[case::purpose(
    "mistral",
    "mistral/mistral-small-latest",
    "/mistral/v1/files?purpose=assistants"
)]
#[case::listing("gemini", "gemini/gemini-2.5-flash", "/gemini/v1/files")]
#[tokio::test]
async fn invalid_file_list(#[case] provider: &str, #[case] model: &str, #[case] path: &str) {
    let app = file_app(provider, model, "http://127.0.0.1:1");
    assert_invalid_request(app, get(path)).await;
}

#[rstest]
#[case::delete(delete("/unknown-provider/v1/files/f"))]
#[case::retrieve(get("/unknown-provider/v1/files/f"))]
#[case::retrieve_ignores_list_target(get("/unknown-provider/v1/files/f?target_model_names=m"))]
#[case::empty_model(get("/unknown-provider/v1/files/f?model="))]
#[case::content(get("/unknown-provider/v1/files/f/content"))]
#[case::list(get("/unknown-provider/v1/files"))]
#[case::venice_upload(multipart("/veniceai/v1/files", &[("purpose", "assistants")]))]
#[case::venice_content(get("/veniceai/v1/files/f/content"))]
#[case::upload({
    let mut request = upload("openai", "assistants");
    *request.uri_mut() = "/unknown-provider/v1/files".parse().unwrap();
    request
})]
#[tokio::test]
async fn unknown_provider_in_path(#[case] request: Request<Body>) {
    let (state, _) = gateway("files_settings: []");
    let app = file_router(state);
    assert_invalid_request(app, request).await;
}

#[tokio::test]
async fn invalid_upload_path_without_settings() {
    let (state, _) = gateway("");
    let app = file_router(state);
    let mut request = upload("openai", "assistants");
    *request.uri_mut() = "/no%20such%20provider/v1/files".parse().unwrap();
    assert_invalid_request(app, request).await;
}

#[rstest]
#[case::no_key(Request::get("/unknown-provider/v1/files").body(Body::empty()).unwrap(), StatusCode::UNAUTHORIZED)]
#[case::query(
    get("/v1/files?custom_llm_provider=unknown-provider"),
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::legacy(get(&format!("/unknown-provider/v1/files/{LEGACY}")), StatusCode::INTERNAL_SERVER_ERROR)]
#[case::valid_path_without_settings({
    let mut request = upload("openai", "assistants");
    *request.uri_mut() = "/openai/v1/files".parse().unwrap();
    request
}, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn file_path_preserves_other_failures(
    #[case] request: Request<Body>,
    #[case] expected: StatusCode,
) {
    let (state, _) = gateway("");
    let app = file_router(state);
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, expected, "{body}");
    assert_eq!(body.pointer("/error/code").unwrap(), expected.as_str());
}

const PATH_ERROR: &str = "'unknown-provider' is not a valid LlmProviders";

#[rstest]
#[case::same_length(
    PROVIDER_FILE_PATH,
    get("/unknown-provider/v1/files/f"),
    "'another-provider' is not a valid LlmProviders"
)]
#[case::identical_upload(
    PROVIDER_FILES_PATH,
    multipart("/unknown-provider/v1/files", &[("purpose", "assistants")]),
    PATH_ERROR
)]
#[tokio::test]
async fn unrelated_handler_failure(
    #[case] route: &str,
    #[case] request: Request<Body>,
    #[case] message: &'static str,
) {
    let (state, _) = gateway("files_settings: []");
    let failure = any(move || async move {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            message,
            "internal_server_error",
            "500",
        )
    });
    let app = Router::new()
        .route(route, failure)
        .layer(from_fn(stage))
        .layer(Extension(state));
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body.pointer("/error/message").unwrap(), message);
}

#[tokio::test]
async fn upload_keeps_settings_failure() {
    let (state, _) = gateway("files_settings: [123]");
    let app = file_router(state);
    let request = multipart("/abcde/v1/files", &[("purpose", "assistants")]);
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        body.pointer("/error/message").unwrap(),
        "'int' object has no attribute 'get'"
    );
}

#[rstest]
#[case::same_length(
    get("/unknown-provider/v1/files/f?model=m"),
    "'another-provider' is not a valid LlmProviders",
    "/v1/files/f"
)]
#[case::identical(get("/unknown-provider/v1/files/f?model=m"), PATH_ERROR, "/v1/files/f")]
#[case::header({
    let mut request = get("/unknown-provider/v1/files/f");
    request.headers_mut().insert("x-litellm-model", "m".parse().unwrap());
    request
}, PATH_ERROR, "/v1/files/f")]
#[case::embedded(
    get("/unknown-provider/v1/files/file-bGl0ZWxsbTpmO21vZGVsLG0"),
    PATH_ERROR,
    "/v1/files/f"
)]
#[case::list_target(
    get("/unknown-provider/v1/files?target_model_names=m"),
    PATH_ERROR,
    "/v1/files"
)]
#[case::multipart_model(
    multipart("/unknown-provider/v1/files", &[("purpose", "assistants"), ("model", "m")]),
    PATH_ERROR,
    "/v1/files"
)]
#[tokio::test]
async fn model_routed_provider_failure_is_preserved(
    #[case] request: Request<Body>,
    #[case] failure: &'static str,
    #[case] path: &str,
) {
    let (base, seen, _tasks) = upstream(StatusCode::INTERNAL_SERVER_ERROR, failure).await;
    let settings = format!("{}files_settings: []", deployment("m", "d", &base));
    let (state, _) = gateway(&settings);
    let app = file_router(state);
    let method = request.method().clone();
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
    assert_eq!(body.pointer("/error/message").unwrap(), failure);
    assert_eq!(
        seen_lines(&seen),
        [format!("{method} {path} Bearer sk-batch-read")]
    );
}

fn json_model(mut request: Request<Body>) -> Request<Body> {
    request
        .headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    *request.body_mut() = Body::from(r#"{"model":"m"}"#);
    request
}

#[rstest]
#[case::query_upload(multipart("/veniceai/v1/files?model=m", &[("purpose", "assistants")]))]
#[case::same_upload_provider(multipart(
    "/veniceai/v1/files",
    &[("purpose", "assistants"), ("model", "m")],
))]
#[case::different_content_provider(get("/unknown-provider/v1/files/f/content?model=m"))]
#[case::query_retrieve(get("/unknown-provider/v1/files/f?model=m"))]
#[case::list_target(get("/unknown-provider/v1/files?target_model_names=m"))]
#[case::json_content(json_model(get("/unknown-provider/v1/files/f/content")))]
#[case::query_delete(delete("/unknown-provider/v1/files/f?model=m"))]
#[tokio::test]
async fn unknown_model_provider(#[case] request: Request<Body>) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, FILE).await;
    let models = deployment("m", "d", &base).replace("openai/gpt-4o", "veniceai/gpt-4o");
    let (state, _) = gateway(&format!("{models}files_settings: []"));
    let app = file_router(state);
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
    assert!(body.pointer("/error/param").unwrap().is_null());
    assert_eq!(
        body.pointer("/error/message").unwrap(),
        "'veniceai' is not a valid LlmProviders"
    );
    assert!(seen_lines(&seen).is_empty());
}

#[rstest]
#[case::delete(
    delete("/files/f?model=query"),
    "openai/gpt-4o-mini",
    OK,
    "/v1/files/f"
)]
#[case::retrieve(
    get("/unknown-provider/v1/files/f?model=query"),
    "veniceai/gpt-4o",
    FILE,
    "/v1/files/f"
)]
#[case::list(
    get("/unknown-provider/v1/files?model=query"),
    "veniceai/gpt-4o",
    r#"{"object":"list","data":[],"has_more":false}"#,
    "/v1/files"
)]
#[tokio::test]
async fn query_model_wins_over_json(
    #[case] request: Request<Body>,
    #[case] body_model: &str,
    #[case] reply_body: &'static str,
    #[case] path: &str,
) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, reply_body).await;
    let mut models = deployment("m", "body-id", &base)
        .replace("openai/gpt-4o", body_model)
        .replace("sk-batch-read", "sk-body");
    models.push_str(deployment("query", "query-id", &base).trim_start_matches("model_list:\n"));
    assert_model_request(&models, json_model(request), path, &seen).await;
}

#[rstest]
#[case::delete(delete("/unknown-provider/v1/files/f?model=m"), OK, "/v1/files/f")]
#[case::content(
    get("/unknown-provider/v1/files/f/content?model=m"),
    "hello",
    "/v1/files/f/content"
)]
#[tokio::test]
async fn sdk_resolves_model_provider(
    #[case] request: Request<Body>,
    #[case] reply_body: &'static str,
    #[case] path: &str,
) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, reply_body).await;
    let models = deployment("m", "d", &base).replace(
        "openai/gpt-4o",
        "azure/command-a-03-2025\n      custom_llm_provider: veniceai",
    );
    assert_model_request(&models, request, path, &seen).await;
}

async fn assert_model_request(models: &str, request: Request<Body>, path: &str, seen: &Seen) {
    let (state, _) = gateway(models);
    let app = file_router(state);
    let method = request.method().clone();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        seen_lines(seen),
        [format!("{method} {path} Bearer sk-batch-read")]
    );
}

#[tokio::test]
async fn model_overrides_upload_path() {
    let (base, seen, _tasks) = upstream(StatusCode::OK, FILE).await;
    let (state, _) = gateway(&deployment("m", "d", &base));
    let app = file_router(state);
    let mut request = upload("azure", "assistants");
    *request.uri_mut() = "/unknown-provider/v1/files?model=m".parse().unwrap();
    let (status, record) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record.get("id").unwrap(), "file-bGl0ZWxsbTpmO21vZGVsLG0");
    assert_eq!(seen_lines(&seen), ["POST /v1/files Bearer sk-batch-read"]);
}

async fn assert_invalid_request(app: Router, request: Request<Body>) {
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
}

#[tokio::test]
async fn non_native_file_list() {
    let (state, _) = gateway("");
    let app = file_router(state);
    let response = app.oneshot(get("/anthropic/v1/files")).await.unwrap();
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let message = body.pointer("/error/message").unwrap().as_str().unwrap();
    assert!(message.contains("AnthropicFilesConfig"), "{message}");
}

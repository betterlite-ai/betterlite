#![cfg(test)]

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{MASTER, OK, answer_of, delete, deployment, gateway, router};

const FILE: &str = r#"{"id":"f","object":"file","bytes":5,"created_at":1,"filename":"note.txt","purpose":"assistants"}"#;

fn upload() -> Request<Body> {
    let parts = [
        MultipartPart {
            name: "purpose".to_owned(),
            file_name: None,
            content_type: None,
            data: b"assistants".to_vec(),
        },
        MultipartPart {
            name: "file".to_owned(),
            file_name: Some("note.txt".to_owned()),
            content_type: Some("text/plain".to_owned()),
            data: b"hello".to_vec(),
        },
    ];
    let bytes = encode("example", &parts).unwrap();
    Request::post("/files")
        .header("authorization", MASTER)
        .header("content-type", "multipart/form-data; boundary=example")
        .body(Body::from(bytes))
        .unwrap()
}

fn get(path: &str) -> Request<Body> {
    Request::get(path)
        .header("authorization", MASTER)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn composed_file_lifecycle() {
    let json = [("content-type", "application/json")];
    let page = format!(
        r#"{{"object":"list","data":[{FILE}],"has_more":false,"first_id":"f","last_id":"f"}}"#
    );
    let provider = serve_each(vec![
        reply("200 OK", &json, FILE),
        reply("200 OK", &json, FILE),
        reply("200 OK", &[("content-type", "text/plain")], "hello"),
        reply("200 OK", &json, &page),
        reply("200 OK", &json, OK),
    ])
    .unwrap();
    let base = format!("http://{}/v1", provider.address);
    let settings = format!(
        "{}files_settings:\n  - custom_llm_provider: openai\n    api_base: {base}\n    api_key: sk-upload\n",
        deployment("m", "d", &base)
    );
    let (state, _hooks) = gateway(&settings);
    let app = router(state, Router::new(), Router::new());
    let (created, record) = answer_of(app.clone().oneshot(upload()).await.unwrap()).await;
    assert_eq!(created, StatusCode::OK, "{record}");
    assert_eq!(record.get("id").unwrap(), "f");
    let (retrieved, item) = answer_of(app.clone().oneshot(get("/v1/files/f")).await.unwrap()).await;
    assert_eq!(retrieved, StatusCode::OK, "{item}");
    assert_eq!(item.get("filename").unwrap(), "note.txt");
    let download = app
        .clone()
        .oneshot(get("/openai/v1/files/f/content"))
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(to_bytes(download.into_body(), 1024).await.unwrap(), "hello");
    let (listed, files) = answer_of(app.clone().oneshot(get("/files")).await.unwrap()).await;
    assert_eq!(listed, StatusCode::OK, "{files}");
    assert_eq!(files.pointer("/data/0/id").unwrap(), "f");
    let (removed, result) = answer_of(app.oneshot(delete("/files/f")).await.unwrap()).await;
    assert_eq!(removed, StatusCode::OK, "{result}");
    assert_eq!(result.get("deleted").unwrap(), true);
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

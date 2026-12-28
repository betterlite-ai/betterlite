use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::ALLOW;
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{CONTENT, FILE_PART, FILES, Fixture, ITEM, request};
use crate::api::batch_create_route::tests::answer_of;
use crate::api::container_file_requests::tests::support::{
    FakeProcessing, bytes_reply, json_reply,
};
use crate::routes::tests::{router, state_in};

#[rstest]
#[case::list(Method::GET, FILES, "alist_container_files")]
#[case::upload(Method::POST, FILES, "aupload_container_file")]
#[case::retrieve(Method::GET, ITEM, "aretrieve_container_file")]
#[case::delete(Method::DELETE, ITEM, "adelete_container_file")]
#[case::content(Method::GET, CONTENT, "aretrieve_container_file_content")]
#[tokio::test]
async fn route_aliases(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: &str,
    #[values("", "/v1")] prefix: &str,
) {
    let result = if path == CONTENT {
        bytes_reply(b"raw")
    } else {
        json_reply()
    };
    let fixture = Fixture::new(FakeProcessing::replying(result));
    let uri = format!("{prefix}{path}");
    let response = fixture.send(request(method, &uri, FILE_PART)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = fixture.processing.processed();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].route_type, expected);
    assert_eq!(calls[0].model, None);
    assert_eq!(fixture.access.events()[0], "check:box:alice:openai");
}

#[rstest]
#[case::collection(Method::DELETE, FILES)]
#[case::item(Method::POST, ITEM)]
#[case::content(Method::PUT, CONTENT)]
#[case::head_collection(Method::HEAD, FILES)]
#[case::head_item(Method::HEAD, ITEM)]
#[case::head_content(Method::HEAD, CONTENT)]
#[tokio::test]
async fn wrong_methods(
    #[case] method: Method,
    #[case] path: &str,
    #[values("", "/v1")] prefix: &str,
) {
    let fixture = Fixture::new(FakeProcessing::default());
    let response = fixture
        .send(request(method.clone(), &format!("{prefix}{path}"), ""))
        .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[ALLOW], "GET");
    if method != Method::HEAD {
        assert_eq!(answer_of(response).await.1["detail"], "Method Not Allowed");
    }
    assert!(fixture.access.events().is_empty());
}

#[tokio::test]
async fn mounted_list_preserves_query() {
    let body = r#"{"object":"list","data":[],"has_more":false,"first_id":null,"last_id":null}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    let provider = serve(answer, Duration::ZERO).unwrap();
    let env = BTreeMap::from([
        (
            "OPENAI_BASE_URL".to_owned(),
            format!("http://{}/v1", provider.address),
        ),
        ("OPENAI_API_KEY".to_owned(), "sk-upstream".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("model_list: []\ngeneral_settings: {master_key: sk-master}\n")
    .unwrap();
    let state = state_in(&config, env);
    let app = router(state, Router::new(), Router::new());
    let call = Request::get("/v1/containers/box/files?order=asc&limit=2&limit=001&junk=x&after=f")
        .header("authorization", "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let (status, page) = answer_of(app.oneshot(call).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["object"], "list");
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || provider.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        sent.line,
        "GET /v1/containers/box/files?after=f&limit=001&order=asc HTTP/1.1"
    );
}

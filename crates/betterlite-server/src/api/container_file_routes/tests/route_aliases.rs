use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::ALLOW;
use axum::http::{Method, Request, StatusCode};
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{CONTENT, FILE_PART, FILES, Fixture, ITEM, request};
use crate::api::batch_create_route::tests::answer_of;
use crate::api::container_file_requests::tests::support::{
    FakeProcessing, bytes_reply, caller, json_reply,
};
use crate::app::inference::mount;
use crate::app::inference::router_calls::router_calls;
use crate::app::tests::master_key_config;
use crate::routes::tests::{ReplicaPair, executor_and_shared, router, state_for};
use crate::state::ServerState;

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
#[case::put_collection(Method::PUT, FILES)]
#[case::put_item(Method::PUT, ITEM)]
#[case::head_collection(Method::HEAD, FILES)]
#[case::head_item(Method::HEAD, ITEM)]
#[case::head_content(Method::HEAD, CONTENT)]
#[tokio::test]
async fn wrong_methods(
    #[case] method: Method,
    #[case] path: &str,
    #[values("", "/v1")] prefix: &str,
) {
    let app = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let call = Request::builder()
        .method(method.clone())
        .uri(format!("{prefix}{path}"))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[ALLOW], "GET");
    if method != Method::HEAD {
        assert_eq!(answer_of(response).await.1["detail"], "Method Not Allowed");
    }
}

fn mounted(pair: &ReplicaPair, base: String) -> Router {
    let env = BTreeMap::from([
        ("OPENAI_BASE_URL".to_owned(), base),
        ("OPENAI_API_KEY".to_owned(), "sk-upstream".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("model_list: []\ngeneral_settings: {master_key: sk-master}\n")
    .unwrap();
    let (executor, shared) = executor_and_shared(&config, env, Some(pair.stores.clone()));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let calls = router_calls(&state).unwrap();
    mount(Router::new(), &state, &calls)
        .layer(Extension(caller("alice")))
        .layer(Extension(state))
}

#[tokio::test]
async fn mounted_list_preserves_query() {
    let created =
        r#"{"id":"box","object":"container","created_at":123,"status":"running","name":"box"}"#;
    let body = r#"{"object":"list","data":[],"has_more":false,"first_id":null,"last_id":null}"#;
    let answer = |text| reply("200 OK", &[("content-type", "application/json")], text);
    let provider = serve_each(vec![answer(created), answer(body)]).unwrap();
    let pair = ReplicaPair::open().await;
    let app = mounted(&pair, format!("http://{}/v1", provider.address));
    let miss = Request::get(FILES).body(Body::empty()).unwrap();
    let denied = app.clone().oneshot(miss).await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let create = Request::post("/v1/containers")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"box"}"#))
        .unwrap();
    let recorded = app.clone().oneshot(create).await.unwrap();
    assert_eq!(recorded.status(), StatusCode::OK);
    let call = Request::get("/v1/containers/box/files?order=asc&limit=2&limit=001&junk=x&after=f")
        .body(Body::empty())
        .unwrap();
    let (status, page) = answer_of(app.oneshot(call).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["object"], "list");
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || provider.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        sent[1].line,
        "GET /v1/containers/box/files?after=f&limit=001&order=asc HTTP/1.1"
    );
    pair.close().await;
}

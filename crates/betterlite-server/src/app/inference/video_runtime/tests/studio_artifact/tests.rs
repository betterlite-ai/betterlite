#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tower::ServiceExt as _;

use super::{Deployment, boot, config};

pub(super) fn check_headers(headers: &HeaderMap, authenticated: bool) {
    if !authenticated {
        assert!(!headers.values().any(|field| field == "studio-key"));
    }
    let expected = [
        ("x-goog-api-key", "studio-key"),
        ("authorization", "Bearer operation"),
        ("cookie", "session=operation"),
        ("x-caller", "custom"),
        ("content-type", "application/json"),
    ];
    for (name, value) in expected {
        if authenticated {
            assert!(
                headers.get(name).is_some_and(|field| field == value),
                "{name}"
            );
        } else {
            assert!(!headers.contains_key(name), "{name}");
        }
    }
}

async fn gateway(base: &str) -> Router {
    let mut source = config(base, Deployment::Studio, "");
    let row = source.model_list.first_mut().unwrap();
    row.litellm_params.timeout = Some(0.05_f64);
    let (app, state) = boot(&source).await;
    let live = state.shared.router.get().unwrap();
    let mut catalog = live.catalog.write().unwrap();
    let deployment = Arc::make_mut(&mut catalog).models.first_mut().unwrap();
    let extra =
        r#"{"authorization":"Bearer operation","cookie":"session=operation","x-caller":"custom"}"#;
    deployment.litellm_params.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(extra).unwrap(),
    );
    app
}

pub(super) async fn fetch(input: Request<Body>, same_origin: bool) -> (Response, HeaderMap) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    let (record, mut received) = mpsc::channel(2);
    let download = record.clone();
    let artifact = Router::new().route(
        "/scene.mp4",
        get(move |headers: HeaderMap| async move {
            download.try_send(headers).unwrap();
            sleep(Duration::from_millis(150)).await;
            ([("content-type", "application/octet-stream")], "a\0b")
        }),
    );
    let (api, origin) = if same_origin {
        (artifact, base.clone())
    } else {
        let cdn = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = cdn.local_addr().unwrap();
        tasks.spawn(async move { axum::serve(cdn, artifact).await.unwrap() });
        (Router::new(), format!("http://{address}"))
    };
    let body = format!(
        r#"{{"name":"operations/scene1","done":true,"response":{{"generateVideoResponse":{{"generatedSamples":[{{"video":{{"uri":"{origin}/scene.mp4"}}}}]}}}}}}"#
    );
    let operation = get(move |headers: HeaderMap| async move {
        record.try_send(headers).unwrap();
        sleep(Duration::from_millis(150)).await;
        ([("content-type", "application/json")], body)
    });
    let provider = api.route("/v1beta/operations/scene1", operation);
    tasks.spawn(async move { axum::serve(listener, provider).await.unwrap() });
    let response = gateway(&base).await.oneshot(input).await.unwrap();
    check_headers(&received.try_recv().unwrap(), true);
    (response, received.try_recv().unwrap())
}

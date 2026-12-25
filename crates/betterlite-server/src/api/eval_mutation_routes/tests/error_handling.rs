use std::io;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, StatusCode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use futures_util::stream;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::api::eval_call_route::EvalRouteError;
use crate::routes::tests::{empty_config, state_for};

use super::{CANCEL, Deployment, Failure, ITEM, app, finish, inspect, proceed, request};

#[tokio::test]
async fn pre_call_failure() {
    let observed = inspect(request(Method::POST, ITEM, "{}")).await;
    assert_eq!(observed.route, "aupdate_eval");
}

#[tokio::test]
async fn wrong_model_type_kept_for_validation() {
    let observed = inspect(request(
        Method::DELETE,
        "/v1/evals/ev-123?model=query",
        r#"{"model":9}"#,
    ))
    .await;
    assert_eq!(observed.model, None);
    assert_eq!(observed.data.get("model").unwrap(), 9_u8);
}

#[tokio::test]
async fn invalid_argument() {
    let (router, calls) = app(Some(Deployment(String::new())));
    let response = router
        .oneshot(proceed(Method::POST, ITEM, r#"{"name":5}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        matches!(calls.caught.get(), Some(Failure::BadArguments(error)) if error.path().to_string() == "name")
    );
}

#[tokio::test]
async fn invalid_timeout() {
    let (router, calls) = app(Some(Deployment(String::new())));
    let response = router
        .oneshot(proceed(Method::POST, CANCEL, r#"{"timeout":-1}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(matches!(calls.caught.get(), Some(Failure::Timeout(_))));
}

#[rstest]
#[case::delete(Method::DELETE, ITEM)]
#[case::cancel(Method::POST, CANCEL)]
#[tokio::test]
async fn unsupported_provider(#[case] method: Method, #[case] path: &str) {
    let (router, calls) = app(Some(Deployment(String::new())));
    let response = router
        .oneshot(proceed(method, path, r#"{"custom_llm_provider":"azure"}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let Some(Failure::Lifecycle(failure)) = calls.caught.get() else {
        panic!("expected a lifecycle failure");
    };
    assert_eq!(failure.class.metadata().status_code, 400);
    assert!(failure.error.to_string().contains("azure"));
}

#[tokio::test]
async fn unreadable_stream() {
    let (router, calls) = app(None);
    let mut incoming = request(Method::POST, ITEM, "");
    let chunks = [Ok("{"), Err(io::Error::other("broken body"))];
    *incoming.body_mut() = Body::from_stream(stream::iter(chunks));
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        to_bytes(response.into_body(), 128).await.unwrap(),
        "Failed to buffer the request body"
    );
    assert!(calls.admitted.get().is_none());
    assert!(calls.caught.get().is_none());
}

#[tokio::test]
async fn oversized_body() {
    let (router, calls) = app(None);
    let mut incoming = request(Method::DELETE, ITEM, "");
    let mut config = empty_config();
    config.sections.request_size_limit.max_request_size_mb = Some(0.5_f64);
    incoming.extensions_mut().insert(state_for(&config));
    *incoming.body_mut() = Body::from(vec![b' '; 0x0008_0001]);
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(calls.admitted.get().is_none());
    assert!(calls.caught.get().is_none());
}

#[tokio::test]
async fn caller_destination() {
    let (router, calls) = app(None);
    let response = router
        .oneshot(proceed(
            Method::DELETE,
            ITEM,
            r#"{"api_base":"https://example.org"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(calls.caught.get().is_none());
}

#[rstest]
#[case::update(Method::POST, ITEM, "aupdate_eval")]
#[case::delete(Method::DELETE, ITEM, "adelete_eval")]
#[case::cancel(Method::POST, CANCEL, "acancel_eval")]
#[tokio::test]
async fn routing_failure(#[case] method: Method, #[case] path: &str, #[case] expected: &str) {
    let (router, calls) = app(Some(Deployment(String::new())));
    let response = router
        .oneshot(proceed(method, path, r#"{"user_config":{}}"#))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        matches!(calls.caught.get(), Some(Failure::Route(EvalRouteError::RouterMethodMissing {route_type})) if *route_type == expected)
    );
}

#[rstest]
#[case::update(Method::POST, ITEM, "aupdate_eval")]
#[case::delete(Method::DELETE, ITEM, "adelete_eval")]
#[case::cancel(Method::POST, CANCEL, "acancel_eval")]
#[tokio::test]
async fn provider_failure(#[case] method: Method, #[case] path: &str, #[case] route: &str) {
    let server = serve(
        reply(
            "401 Unauthorized",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"unauthorized"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let (router, calls) = app(Some(Deployment(format!("http://{}", server.address))));
    let response = router.oneshot(proceed(method, path, "{}")).await.unwrap();
    assert_eq!(response.headers().get("x-handled").unwrap(), "yes");
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(calls.admitted.get().unwrap().route, route);
    let class = match calls.caught.get().unwrap() {
        Failure::Update(failure) => &failure.class,
        Failure::Lifecycle(failure) => &failure.class,
        Failure::PreCall(_)
        | Failure::Route(_)
        | Failure::Key(_)
        | Failure::BadArguments(_)
        | Failure::Timeout(_)
        | Failure::Logging(_) => panic!("expected an SDK exception"),
    };
    assert_eq!(class.metadata().status_code, 401);
    assert!(finish(server).await.line.contains(path));
}

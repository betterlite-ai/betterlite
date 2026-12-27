use axum::Router;
use axum::body::Body;
use axum::extract::Extension;
use axum::http::Request;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;

use crate::routes::tests::router as application;
use crate::routes::tests::state_for;

use super::*;

#[derive(Clone, Copy)]
enum CallKind {
    Generation,
    Edit,
}

fn image_request(kind: CallKind, path: &str, key: Option<&str>) -> Request<Body> {
    let (content_type, body) = match kind {
        CallKind::Generation => (
            String::from("application/json"),
            br#"{"prompt":"cat","model":"image-model"}"#.to_vec(),
        ),
        CallKind::Edit => multipart(&[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ]),
    };
    let builder = Request::post(path).header("content-type", content_type);
    let authorized = match key {
        Some(token) => builder.header("authorization", format!("Bearer {token}")),
        None => builder,
    };
    authorized.body(Body::from(body)).expect("the request")
}

// the config router goes in up front, so each image step reads it instead of building its standby router inside the provider's 800 ms accept window
fn booted(config: &Config) -> Router {
    let state = state_for(config);
    let installed = state
        .shared
        .router
        .install_from_config(config, false, RouterConstruction::default())
        .expect("the config router");
    assert!(installed);
    application(state, Router::new(), Router::new()).layer(Extension(TaskTracker::new()))
}

struct Denial {
    status: u16,
    error_type: &'static str,
    param: JsonValue,
    code: &'static str,
}

async fn denied(router: &Router, listener: &TcpListener, request: Request<Body>, denial: &Denial) {
    let (served, response) = tokio::join!(
        provider(listener, (200, ANSWER)),
        router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, denial.status);
    assert_eq!(error_field(&answered, "type"), denial.error_type);
    assert_eq!(error_field(&answered, "param"), denial.param);
    assert_eq!(error_field(&answered, "code"), denial.code);
    assert!(
        served.is_none(),
        "an unauthenticated call reaches no provider"
    );
}

// the full router carries the auth stage, so a caller with no key, an unknown key or the master key meets the real guard
#[rstest]
#[case::v1_generation("/v1/images/generations", CallKind::Generation)]
#[case::bare_generation("/images/generations", CallKind::Generation)]
#[case::deployment_generation(
    "/openai/deployments/openai/dall-e-2/images/generations",
    CallKind::Generation
)]
#[case::v1_edit("/v1/images/edits", CallKind::Edit)]
#[case::bare_edit("/images/edits", CallKind::Edit)]
#[case::deployment_edit("/openai/deployments/gpt-image-1/images/edits", CallKind::Edit)]
#[tokio::test]
async fn image_auth_failures(#[case] path: &str, #[case] kind: CallKind) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let router = booted(&load(&config_source(&base)));

    let missing_key = Denial {
        status: 401,
        error_type: "auth_error",
        param: JsonValue::String(String::from("None")),
        code: "401",
    };
    denied(
        &router,
        &listener,
        image_request(kind, path, None),
        &missing_key,
    )
    .await;
    // a key no database can resolve answers the shared auth path's no-db failure, not a 401
    let unknown_key = Denial {
        status: 400,
        error_type: "no_db_connection",
        param: JsonValue::Null,
        code: "400",
    };
    denied(
        &router,
        &listener,
        image_request(kind, path, Some("sk-wrong")),
        &unknown_key,
    )
    .await;

    let request = image_request(kind, path, Some("sk-test"));
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200, "{path}");
    assert!(served.is_some(), "{path}");
}

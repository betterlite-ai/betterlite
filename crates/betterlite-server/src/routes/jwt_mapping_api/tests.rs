#![cfg(test)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt as _;

use super::routes;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn the_jwt_mapping_routes_are_mounted() {
    let state = state_for(&empty_config());
    let response = routes(&state)
        .oneshot(
            Request::post("/jwt/key/mapping/new")
                .body(Body::empty())
                .expect("the request"),
        )
        .await
        .expect("the router answers");
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

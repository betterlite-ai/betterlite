use super::super::testing::support::state;
use super::super::{routes::router, testing::Fixture};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use std::sync::Arc;
use tower::ServiceExt as _;

#[rstest]
#[case::get_user("GET", "/get/internal_user_settings")]
#[case::get_team("GET", "/get/default_team_settings")]
#[case::patch_user("PATCH", "/update/internal_user_settings")]
#[case::patch_team("PATCH", "/update/default_team_settings")]
#[tokio::test]
async fn missing_identity_denied(#[case] method: &str, #[case] path: &str) {
    let fake = Arc::new(Fixture::default());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from("malformed"))
        .unwrap();
    let response = router(state(&fake, true), Arc::<Fixture>::clone(&fake))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(serde_json::from_slice::<JsonValue>(&bytes).unwrap(), serde_json::from_str::<JsonValue>(r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#).unwrap());
    assert!(fake.observed.events.lock().unwrap().is_empty());
}

#![cfg(test)]

mod overlay;

use super::{fixtures::settings, routes};
use crate::signup_defaults_routes::testing::Fixture;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use std::sync::Arc;
use tower::ServiceExt as _;

#[rstest]
#[case::prediction("POST", "/cost/predict-cache")]
#[case::cache_requests("GET", "/cost_optimization/prompt_caching/requests")]
#[case::semantic_get("GET", "/get/mcp_semantic_filter_settings")]
#[case::semantic_patch("PATCH", "/update/mcp_semantic_filter_settings")]
#[case::websearch_get("GET", "/get/websearch_interception_settings")]
#[case::websearch_patch("PATCH", "/update/websearch_interception_settings")]
#[case::toolsearch_get("GET", "/get/mcp_tool_search_settings")]
#[case::toolsearch_patch("PATCH", "/update/mcp_tool_search_settings")]
#[case::vault_read("GET", "/config_overrides/hashicorp_vault")]
#[case::vault_save("POST", "/config_overrides/hashicorp_vault")]
#[case::vault_delete("DELETE", "/config_overrides/hashicorp_vault")]
#[case::vault_probe("POST", "/config_overrides/hashicorp_vault/test_connection")]
#[case::cyberark_read("GET", "/config_overrides/cyberark")]
#[case::cyberark_update("POST", "/config_overrides/cyberark")]
#[case::cyberark_delete("DELETE", "/config_overrides/cyberark")]
#[case::cyberark_probe("POST", "/config_overrides/cyberark/test_connection")]
#[case::discount_update("PATCH", "/config/cost_discount_config")]
#[case::margin_read("GET", "/config/cost_margin_config")]
#[case::unpriced_update("PATCH", "/config/block_requests_for_models_without_pricing")]
#[case::redis_save("POST", "/coordination_redis/settings")]
#[case::redis_test("POST", "/coordination_redis/settings/test")]
#[case::signup_update("PATCH", "/update/internal_user_settings")]
#[case::team_update("PATCH", "/update/default_team_settings")]
#[case::ip_add("POST", "/add/allowed_ip")]
#[case::ip_delete("POST", "/delete/allowed_ip")]
#[case::ui_update("PATCH", "/update/ui_settings")]
#[case::sso_update("PATCH", "/update/sso_settings")]
#[case::eu_compliance("POST", "/compliance/eu-ai-act")]
#[case::cost("GET", "/config/cost_discount_config")]
#[case::margin("PATCH", "/config/cost_margin_config")]
#[case::unpriced("GET", "/config/block_requests_for_models_without_pricing")]
#[case::estimates("POST", "/cost/estimate")]
#[case::redis("GET", "/coordination_redis/settings")]
#[case::compliance("POST", "/compliance/gdpr")]
#[case::release("GET", "/get/latest_release_info")]
#[case::signup("GET", "/get/internal_user_settings")]
#[case::team("GET", "/get/default_team_settings")]
#[case::ips("GET", "/get/allowed_ips")]
#[case::sso("GET", "/get/sso_settings")]
#[case::theme("PATCH", "/update/ui_theme_settings")]
#[case::logo("POST", "/upload/logo")]
#[case::callbacks("GET", "/callbacks/list")]
#[case::catalog("GET", "/callbacks/configs")]
#[case::banner("GET", "/get/user_banner")]
#[case::publish("PATCH", "/update/user_banner")]
#[tokio::test]
async fn mounts_each_keyed_bundle(#[case] method: &str, #[case] path: &str) {
    let fake = Arc::new(Fixture::default());
    let bundled = routes(settings(&fake), Arc::<Fixture>::clone(&fake));
    let response = bundled
        .keyed
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .extension(master_caller())
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
    assert_ne!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let public = bundled
        .public
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ui_settings_get_is_public() {
    let fake = Arc::new(Fixture::default());
    let bundled = routes(settings(&fake), Arc::<Fixture>::clone(&fake));
    let response = bundled
        .public
        .oneshot(
            Request::get("/get/ui_settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["values"]["enable_chat_ui"], false);
    let absent = bundled
        .keyed
        .oneshot(
            Request::get("/get/ui_settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::anonymous_patch("PATCH", "/update/ui_settings", false, 401)]
#[case::public_patch("PATCH", "/update/ui_settings", true, 404)]
#[case::keyed_get("GET", "/get/ui_settings", false, 404)]
#[case::wrong_read_method("PATCH", "/get/ui_settings", true, 405)]
#[case::wrong_update_method("GET", "/update/ui_settings", false, 405)]
#[case::read_suffix("GET", "/get/ui_settings/extra", true, 404)]
#[case::update_suffix("PATCH", "/update/ui_settings/extra", false, 404)]
#[tokio::test]
async fn ui_route_boundaries(
    #[case] method: &str,
    #[case] path: &str,
    #[case] public: bool,
    #[case] status: u16,
) {
    let fake = Arc::new(Fixture::default());
    let bundled = routes(settings(&fake), Arc::<Fixture>::clone(&fake));
    let router = if public {
        bundled.public
    } else {
        bundled.keyed
    };
    let response = router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
}

#[tokio::test]
async fn shared_overlay_reaches_signup_and_public_theme() {
    let fake = Arc::new(Fixture::default());
    let bundled = routes(settings(&fake), Arc::<Fixture>::clone(&fake));
    let response = bundled
        .keyed
        .clone()
        .oneshot(
            Request::get("/get/internal_user_settings")
                .extension(master_caller())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(*fake.observed.events.lock().unwrap(), ["reload"]);
    let public = bundled
        .public
        .oneshot(
            Request::get("/get/ui_theme_settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(public.status(), StatusCode::OK);
    assert_eq!(*fake.observed.events.lock().unwrap(), ["reload", "reload"]);
    let absent = bundled
        .keyed
        .oneshot(
            Request::get("/get/ui_theme_settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::search("/get/search_settings")]
#[case::vault("/get/hashicorp_vault_settings")]
#[case::cyberark("/get/cyberark_settings")]
#[case::prompt("/cache/predict")]
#[tokio::test]
async fn later_bundles_remain_unmounted(#[case] path: &str) {
    let fake = Arc::new(Fixture::default());
    let bundled = routes(settings(&fake), Arc::<Fixture>::clone(&fake));
    let response = bundled
        .keyed
        .merge(bundled.public)
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

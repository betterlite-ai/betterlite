#![cfg(test)]

use super::member_fixture::{
    ANN, MEMBER_CREATE, MEMBER_PATCH, RouterRow, change_before_lock, edit_target, model_state,
    model_write,
};
use super::member_write::{Members, Submission};
use crate::routes;
use crate::routes::tests::{CatalogDatabase, empty_config, state_for};
use crate::state::shared::routed_stores;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Extension, State};
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::openai::body::OpenaiErrorBody;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_capability_slot::member::MemberPolicy as _;
use betterlite_server_management::model_write_fields::teams::{TeamRows as _, WriterTeamRows};
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{RouteMatchAdmitted, admit};

async fn downstream(
    State(calls): State<Arc<AtomicUsize>>,
    Extension(_admitted): Extension<RouteMatchAdmitted>,
) -> &'static str {
    calls.fetch_add(1, Ordering::Relaxed);
    "chat-reached"
}

fn production_router(calls: Arc<AtomicUsize>) -> Router {
    let chat = Router::new()
        .route("/v1/chat/completions", get(downstream))
        .route("/not-recognized", get(downstream))
        .route("/v1/a2a/{agent_id}/message/send", get(downstream))
        .with_state(calls);
    let config = empty_config();
    routes::tests::router(state_for(&config), chat, Router::new())
}

fn request_to(path: &str) -> Request<Body> {
    Request::builder().uri(path).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn stage_is_registered_by_the_production_constructor() {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to("/v1/chat/completions"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, b"chat-reached");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn failure_stops_downstream_with_the_stage_error_body() {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to("/not-recognized"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::list("GET", "/v1/access_group")]
#[case::create("POST", "/v1/access_group")]
#[case::detail("GET", "/v1/access_group/g1")]
#[case::edit("PUT", "/v1/access_group/g1")]
#[case::delete("DELETE", "/v1/access_group/g1")]
#[tokio::test]
async fn access_groups_require_auth_and_reach_the_database_guard(
    #[case] method: &str,
    #[case] path: &str,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-access-admin"));
    let router = routes::tests::router(state_for(&config), Router::new(), Router::new());
    let request = Request::builder().method(method).uri(path);
    let anonymous = request.body(Body::empty()).unwrap();
    let denied = router.clone().oneshot(anonymous).await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let admin = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer sk-access-admin")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(admin).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(body.starts_with(br#"{"detail":{"error":"DB not connected."#));
}

#[rstest]
#[case::project_list("GET", "/project/list")]
#[case::project_info("GET", "/project/info?project_id=p1")]
#[case::project_create("POST", "/project/new")]
#[case::project_update("POST", "/project/update")]
#[case::encoded_separator("GET", "/v1/access_group/g%2F1")]
#[case::extra_segment("PUT", "/v1/access_group/g1/more")]
#[case::empty_id("DELETE", "/v1/access_group/")]
#[case::plural("POST", "/v1/access_groups")]
#[tokio::test]
async fn unmatched_dashboard_paths_answer_before_auth(#[case] method: &str, #[case] path: &str) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-access-admin"));
    let router = routes::tests::router(state_for(&config), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
}

#[tokio::test]
async fn mounted_project_path_still_requires_auth() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-access-admin"));
    let calls = Arc::new(AtomicUsize::new(0));
    let mounted = Router::new()
        .route("/project/list", get(downstream))
        .with_state(Arc::clone(&calls));
    let router = routes::tests::router(state_for(&config), mounted, Router::new());
    let response = router.oneshot(request_to("/project/list")).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn report_route_passes_the_stage_to_its_handler() {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to("/debug/report"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[derive(Deserialize)]
struct ProxyFailure {
    error: OpenaiErrorBody,
}

#[tokio::test]
async fn eval_run_provider_after_auth() {
    let mut servers = JoinSet::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let (client, url) = Box::pin(eval_gateway(&mut servers, Arc::clone(&calls))).await;
    let list = |provider: &str| {
        client
            .client
            .get(format!("{url}?custom_llm_provider={provider}"))
            .header("x-litellm-model", "judge")
            .timeout(Duration::from_secs(10))
    };
    let denied = list("azure").send().await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    // B10113 returns 400 for an unsupported provider, while LiteLLM returns 500.
    let rejected = list("azure").bearer_auth("sk-master").send().await.unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let bytes = rejected.bytes().await.unwrap();
    let failure = serde_json::from_slice::<ProxyFailure>(&bytes).unwrap();
    assert_eq!(failure.error.kind.as_deref(), Some("invalid_request_error"));
    assert_eq!(failure.error.code.as_deref(), Some("400"));
    assert_eq!(failure.error.param, None);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let accepted = list("openai")
        .bearer_auth("sk-master")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    servers.shutdown().await;
}

async fn eval_gateway(
    servers: &mut JoinSet<()>,
    calls: Arc<AtomicUsize>,
) -> (ProxiedClient, String) {
    let path = "/v1/evals/eval_42/runs";
    let upstream = Router::new()
        .route(
            path,
            get(|State(count): State<Arc<AtomicUsize>>| async move {
                count.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"data":[]}"#,
                )
            }),
        )
        .with_state(calls);
    let provider = listen(servers, upstream).await;
    let source = format!(
        "general_settings: {{master_key: sk-master}}
model_list:
  - model_name: judge
    litellm_params: {{model: openai/gpt-4o-mini, api_key: sk-judge, api_base: 'http://{provider}'}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    let installed =
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default());
    assert!(installed.unwrap());
    let client = state.shared.client.clone();
    let app = routes::tests::router(state, Router::new(), Router::new());
    let address = listen(servers, app).await;
    (client, format!("http://{address}{path}"))
}

async fn listen(servers: &mut JoinSet<()>, router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    servers.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    address
}

#[test]
fn agent_discovery_admission() {
    admit("/v1/a2a/discover", "POST").unwrap();
    admit("/v1/a2a/discover/extra", "POST").unwrap_err();
}

#[rstest]
#[case::upper_hex("/v1/a2a/a%2Fb/message/send")]
#[case::lower_hex("/v1/a2a/a%2fb/message/send")]
#[tokio::test]
async fn encoded_separator_is_decoded_before_template_admission(#[case] path: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to(path))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[rstest]
#[case::metadata("/files/nested/slash-id")]
#[case::v1_metadata("/v1/files/nested/slash-id")]
#[case::provider_metadata("/openai/v1/files/nested/slash-id")]
#[case::content("/files/nested/slash-id/content")]
#[case::v1_content("/v1/files/nested/slash-id/content")]
#[case::provider_content("/openai/v1/files/nested/slash-id/content")]
fn nested_file_paths_are_admitted(#[case] path: &str) {
    admit(path, "GET").unwrap();
}

// LiteLLM registers these in key_management_endpoints but omits them from the route tables betterlite ports
#[rstest]
#[case::migrate("/credentials/migrate-encryption", "POST")]
#[case::check("/credentials/migrate-encryption/check", "GET")]
fn credential_migration_routes_are_admitted(#[case] path: &str, #[case] method: &str) {
    admit(path, method).unwrap();
}

#[tokio::test]
async fn credential_list_requires_auth() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-credential-admin"));
    let app = routes::tests::router(state_for(&config), Router::new(), Router::new());
    let denied = app
        .clone()
        .oneshot(request_to("/credentials"))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let request = Request::get("/credentials")
        .header(header::AUTHORIZATION, "Bearer sk-credential-admin")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&*body, br#"{"success":true,"credentials":[]}"#);
}

#[rstest]
#[case::list("/auto_router/shadow_eval", "GET", true)]
#[case::start("/auto_router/shadow_eval/start", "POST", true)]
#[case::start_get("/auto_router/shadow_eval/start", "GET", true)]
#[case::start_head("/auto_router/shadow_eval/start", "HEAD", true)]
#[case::detail(
    "/auto_router/shadow_eval/8f0e1d2c-0000-4000-8000-000000000000",
    "GET",
    true
)]
#[case::stop(
    "/auto_router/shadow_eval/8f0e1d2c-0000-4000-8000-000000000000/stop",
    "POST",
    true
)]
#[case::start_extra("/auto_router/shadow_eval/start/extra", "POST", false)]
#[case::two_segments("/auto_router/shadow_eval/one/two", "GET", false)]
#[case::longer_name("/auto_router/shadow_eval_extra", "GET", false)]
#[case::trailing_slash("/auto_router/shadow_eval/", "GET", false)]
fn shadow_eval_route_admission(#[case] path: &str, #[case] method: &str, #[case] expected: bool) {
    assert_eq!(admit(path, method).is_ok(), expected);
}

#[rstest]
#[case::customer_new("/customer/new")]
#[case::end_user_new("/end_user/new")]
#[case::customer_block("/customer/block")]
#[case::end_user_block("/end_user/block")]
#[case::customer_unblock("/customer/unblock")]
#[case::end_user_unblock("/end_user/unblock")]
#[case::customer_update("/customer/update")]
#[case::end_user_update("/end_user/update")]
#[case::customer_delete("/customer/delete")]
#[case::end_user_delete("/end_user/delete")]
fn customer_write_routes_are_admitted(#[case] path: &str) {
    admit(path, "POST").unwrap();
}

#[tokio::test]
async fn customer_new_passes_the_route_match_stage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to("/customer/new"))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::customer_update("/customer/update")]
#[case::end_user_update("/end_user/update")]
#[case::customer_delete("/customer/delete")]
#[case::end_user_delete("/end_user/delete")]
#[tokio::test]
async fn customer_update_and_delete_pass_the_route_match_stage(#[case] path: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = production_router(Arc::clone(&calls))
        .oneshot(request)
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn shadow_eval_list_passes_the_route_match_stage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to("/auto_router/shadow_eval"))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

// LiteLLM's route tables list no customer, end_user or agent daily activity report, and its router serves them all
#[rstest]
#[case::customer_aggregated("/customer/daily/activity/aggregated")]
#[case::customer_keys("/customer/daily/activity/aggregated/keys")]
#[case::customer_search("/customer/daily/activity/aggregated/search")]
#[case::customer_model_top_keys("/customer/daily/activity/aggregated/model_top_keys")]
#[case::customer_export("/customer/daily/activity/export")]
#[case::end_user_aggregated("/end_user/daily/activity/aggregated")]
#[case::end_user_keys("/end_user/daily/activity/aggregated/keys")]
#[case::end_user_search("/end_user/daily/activity/aggregated/search")]
#[case::end_user_model_top_keys("/end_user/daily/activity/aggregated/model_top_keys")]
#[case::end_user_export("/end_user/daily/activity/export")]
#[case::agent_aggregated("/agent/daily/activity/aggregated")]
#[case::agent_keys("/agent/daily/activity/aggregated/keys")]
#[case::agent_search("/agent/daily/activity/aggregated/search")]
#[case::agent_model_top_keys("/agent/daily/activity/aggregated/model_top_keys")]
#[case::agent_export("/agent/daily/activity/export")]
fn entity_daily_activity_reports_are_admitted(#[case] path: &str) {
    admit(path, "GET").unwrap();
}

#[rstest]
#[case::customer_cache_leakage("/customer/daily/activity/aggregated/cache_leakage_keys")]
#[case::agent_cache_leakage("/agent/daily/activity/aggregated/cache_leakage_keys")]
#[case::end_user_trailing_slash("/end_user/daily/activity/export/")]
fn entity_daily_activity_near_misses_stay_unknown(#[case] path: &str) {
    admit(path, "GET").unwrap_err();
}

#[rstest]
#[case::customer("/customer/daily/activity/aggregated")]
#[case::end_user("/end_user/daily/activity/aggregated/keys")]
#[case::agent("/agent/daily/activity/export")]
#[tokio::test]
async fn entity_daily_activity_passes_the_route_match_stage(#[case] path: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to(path))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn capture_rate_admits_only_the_registered_path() {
    admit("/spend/capture_rate", "GET").unwrap();
    admit("/spend/capture_rate/detail", "GET").unwrap_err();
}

#[test]
fn organization_daily_activity_is_admitted() {
    admit("/organization/daily/activity", "GET").unwrap();
}

// LiteLLM's route tables carry the organization info and delete paths only in ORG_ADMIN_ONLY_ROUTES
#[rstest]
#[case::info("/organization/info", true)]
#[case::delete("/organization/delete", true)]
#[case::info_trailing_slash("/organization/info/", false)]
#[case::delete_trailing_slash("/organization/delete/", false)]
fn organization_admin_only_route_admission(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(admit(path, "GET").is_ok(), expected);
}

// B2342's v2 patch route is a path template its own router registers
#[rstest]
#[case::uuid("/v2/organization/8f0e1d2c-0000-4000-8000-000000000000", true)]
#[case::opaque("/v2/organization/org-1", true)]
#[case::missing_id("/v2/organization/", false)]
#[case::extra_segment("/v2/organization/org-1/extra", false)]
fn organization_v2_patch_route_admission(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(admit(path, "PATCH").is_ok(), expected);
}

#[rstest]
#[case::info("GET", "/organization/info")]
#[case::delete("DELETE", "/organization/delete")]
#[case::v2("PATCH", "/v2/organization/8f0e1d2c-0000-4000-8000-000000000000")]
#[tokio::test]
async fn organization_paths_pass_the_route_match_stage(#[case] method: &str, #[case] path: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = production_router(Arc::clone(&calls))
        .oneshot(request)
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::ui("/team/filter/ui", true)]
#[case::trailing_slash("/team/filter/ui/", false)]
#[case::extra_segment("/team/filter/ui/extra", false)]
fn team_filter_ui_route_admission(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(admit(path, "GET").is_ok(), expected);
}

#[tokio::test]
async fn team_filter_ui_passes_the_route_match_stage() {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-b813-route-admission"));
    let router = routes::tests::router(state_for(&config), Router::new(), Router::new());
    let request = Request::builder()
        .uri("/team/filter/ui")
        .header(header::AUTHORIZATION, "Bearer sk-b813-route-admission")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[rstest]
#[case::get("/auto_router/classifier/default_prompt", "GET", true)]
#[case::post("/auto_router/classifier/default_prompt", "POST", true)]
#[case::head("/auto_router/classifier/default_prompt", "HEAD", true)]
#[case::trailing_slash("/auto_router/classifier/default_prompt/", "GET", false)]
#[case::extra_segment("/auto_router/classifier/default_prompt/extra", "POST", false)]
#[case::near_miss("/auto_router/classifier/default_prompts", "GET", false)]
fn model_prompt_preview_route_admission(
    #[case] path: &str,
    #[case] method: &str,
    #[case] expected: bool,
) {
    assert_eq!(admit(path, method).is_ok(), expected);
}

#[tokio::test]
async fn model_prompt_preview_passes_the_route_match_stage() {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to(
            "/auto_router/classifier/default_prompt?context_window_size=3",
        ))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::make_public("/model_group/make_public", "POST", true)]
#[case::useful_links("/model_hub/update_useful_links", "POST", true)]
#[case::make_public_any_method("/model_group/make_public", "GET", true)]
#[case::make_public_extra_segment("/model_group/make_public/extra", "POST", false)]
#[case::useful_links_extra_segment("/model_hub/update_useful_links_extra", "POST", false)]
#[case::make_public_prefix_only("/model_group", "POST", false)]
fn model_public_settings_route_admission(
    #[case] path: &str,
    #[case] method: &str,
    #[case] expected: bool,
) {
    assert_eq!(admit(path, method).is_ok(), expected);
}

#[rstest]
#[case::list("/public/v1/model_hub", true)]
#[case::facet("/public/v1/model_hub/providers", true)]
#[case::unknown_facet("/public/v1/model_hub/unknown", true)]
#[case::extra_segment("/public/v1/model_hub/providers/extra", false)]
#[case::legacy_hub("/public/model_hub", false)]
fn public_model_hub_route_admission(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(admit(path, "GET").is_ok(), expected);
}

#[rstest]
#[case::make_public("/model_group/make_public")]
#[case::useful_links("/model_hub/update_useful_links")]
#[tokio::test]
async fn public_settings_paths_pass_the_route_match_stage(#[case] path: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to(path))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::model("/model/deprecations", true)]
#[case::v1("/v1/model/deprecations", true)]
#[case::trailing_slash("/model/deprecations/", false)]
#[case::extra_segment("/model/deprecations/extra", false)]
#[case::near_miss("/model/deprecation", false)]
#[case::v1_extra_segment("/v1/model/deprecations/extra", false)]
fn model_deprecation_route_admission(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(admit(path, "GET").is_ok(), expected);
}

#[rstest]
#[case::model("/model/deprecations")]
#[case::v1("/v1/model/deprecations")]
#[tokio::test]
async fn model_deprecation_paths_pass_the_route_match_stage(#[case] path: &str) {
    let calls = Arc::new(AtomicUsize::new(0));
    let response = production_router(Arc::clone(&calls))
        .oneshot(request_to(path))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::base("/scim/v2", true)]
#[case::base_slash("/scim/v2/", true)]
#[case::resource_types("/scim/v2/ResourceTypes", true)]
#[case::resource_type("/scim/v2/ResourceTypes/User", true)]
#[case::schemas("/scim/v2/Schemas", true)]
#[case::schema("/scim/v2/Schemas/urn:ietf:params:scim:schemas:core:2.0:User", true)]
#[case::nested_schema("/scim/v2/Schemas/a/b/c", true)]
#[case::provider_config("/scim/v2/ServiceProviderConfig", true)]
#[case::bulk("/scim/v2/Bulk", false)]
#[case::me("/scim/v2/Me", false)]
#[case::users("/scim/v2/Users", true)]
#[case::user("/scim/v2/Users/u-ann", true)]
#[case::groups("/scim/v2/Groups", true)]
#[case::group("/scim/v2/Groups/t-alpha", true)]
#[case::nested_user("/scim/v2/Users/a/b", false)]
#[case::nested_group("/scim/v2/Groups/a/b", false)]
#[case::empty_resource_type("/scim/v2/ResourceTypes/", false)]
#[case::deep_resource_type("/scim/v2/ResourceTypes/User/extra", false)]
#[case::empty_schema("/scim/v2/Schemas/", false)]
fn scim_route_admission(#[case] path: &str, #[case] expected: bool) {
    assert_eq!(admit(path, "GET").is_ok(), expected);
}

#[rstest]
#[case::list("/scim/v2/placeholders", "GET", true)]
#[case::merge("/scim/v2/placeholders/person@example.org/merge", "POST", true)]
#[case::empty("/scim/v2/placeholders//merge", "POST", false)]
#[case::nested("/scim/v2/placeholders/a/b/merge", "POST", false)]
#[case::extra("/scim/v2/placeholders/a", "GET", false)]
fn placeholder_admission(#[case] path: &str, #[case] method: &str, #[case] expected: bool) {
    assert_eq!(admit(path, method).is_ok(), expected);
}

enum Area {
    Management,
    Models,
    Spend,
    Agents,
    Inference,
    Operations,
}

impl Area {
    fn admits(self, route: &str, method: &str) -> bool {
        match self {
            Self::Management => super::management::admits(route),
            Self::Models => super::models::admits(route),
            Self::Spend => super::spend::admits(route),
            Self::Agents => super::agents::admits(route, method),
            Self::Inference => super::inference::admits(route, method),
            Self::Operations => super::operations::admits(route),
        }
    }
}

#[rstest]
#[case::management_routes(Area::Management, "POST", "/user/new")]
#[case::self_managed_routes(Area::Management, "POST", "/session/logout")]
#[case::admin_viewer_routes(Area::Management, "GET", "/audit")]
#[case::keyed_paths(Area::Management, "POST", "/invitation/update")]
#[case::customer_write_routes(Area::Management, "POST", "/customer/new")]
#[case::budget_routes(Area::Management, "POST", "/budget/new")]
#[case::tag_route_paths(Area::Management, "POST", "/tag/new")]
#[case::team_filter_ui(Area::Management, "GET", "/team/filter/ui")]
#[case::team_model_add(Area::Management, "POST", "/team/model/add")]
#[case::team_model_delete(Area::Management, "POST", "/team/model/delete")]
#[case::prompts(Area::Management, "GET", "/prompts/list")]
#[case::organization_create(Area::Management, "POST", "/organization/new")]
#[case::organization_admin_only(Area::Management, "GET", "/organization/info")]
#[case::organization_v2_patch(Area::Management, "PATCH", "/v2/organization/org-1")]
#[case::credential_methods(Area::Management, "GET", "/credentials")]
#[case::scim_routes(Area::Management, "GET", "/scim/v2/Users")]
#[case::scim_placeholder_routes(Area::Management, "GET", "/scim/v2/placeholders")]
#[case::memory_list(Area::Management, "GET", "/v1/memory")]
#[case::memory_nested_key(Area::Management, "PUT", "/v1/memory/team/notes/today")]
#[case::model_block_routes(Area::Models, "POST", "/model/block")]
#[case::model_deprecation_routes(Area::Models, "GET", "/model/deprecations")]
#[case::make_public_path(Area::Models, "POST", "/model_group/make_public")]
#[case::useful_links_path(Area::Models, "POST", "/model_hub/update_useful_links")]
#[case::router_settings_paths(Area::Models, "GET", "/router/settings")]
#[case::auto_router_read_paths(Area::Models, "GET", "/auto_router/benchmarks")]
#[case::shadow_eval_routes(Area::Models, "GET", "/auto_router/shadow_eval")]
#[case::spend_facet_paths(Area::Spend, "GET", "/management/v1/spend_logs/end_users")]
#[case::daily_activity_registered(Area::Spend, "GET", "/customer/daily/activity/aggregated")]
#[case::cache_activity_path(Area::Spend, "GET", "/global/activity/cache_hits")]
#[case::organization_activity_path(Area::Spend, "GET", "/organization/daily/activity")]
#[case::tool_route_patterns(Area::Agents, "POST", "/v1/tool/my_tool/overrides")]
#[case::mcp_discovery(Area::Agents, "GET", "/v1/mcp/server")]
#[case::agent_identity_providers(Area::Agents, "GET", "/v1/agents/identity/providers")]
#[case::agent_identity_status(Area::Agents, "GET", "/v1/agents/agent-1/identity")]
#[case::agent_identity_other_method(Area::Agents, "POST", "/v1/agents/identity/providers")]
#[case::llm_api_route(Area::Inference, "POST", "/v1/chat/completions")]
#[case::resource_route_patterns(Area::Inference, "GET", "/v1/models/gpt-4o")]
#[case::vector_route(Area::Inference, "GET", "/v1/indexes")]
#[case::event_logging_path(Area::Inference, "POST", "/api/event_logging/batch")]
#[case::info_routes(Area::Operations, "GET", "/health")]
#[case::authenticated_health_paths(Area::Operations, "GET", "/health/backlog")]
#[case::debug_report_path(Area::Operations, "GET", "/debug/report")]
#[case::callback_logs_path(Area::Operations, "POST", "/v1/rust_control_plane/logs")]
fn area_admission(#[case] area: Area, #[case] method: &str, #[case] route: &str) {
    assert!(area.admits(route, method));
    admit(route, method).unwrap();
}

#[rstest]
#[case::nested_status("/v1/agents/a/b/identity")]
#[case::providers_child("/v1/agents/identity/providers/x")]
fn agent_identity_admission_stops_at_the_two_paths(#[case] route: &str) {
    assert!(!Area::Agents.admits(route, "GET"));
}

#[rstest]
#[case::ordinary(&[])]
// An existing AuthContext is sufficient even when the route's auth middleware is skipped.
#[case::preauthenticated(&["/model/*"])]
#[tokio::test]
async fn member_creates_and_edits_only_their_own_router(#[case] public_routes: &[&str]) {
    let database = CatalogDatabase::open(6).await;
    let state = model_state(&database, public_routes).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    let created = model_write(&app, "/model/new", ANN, MEMBER_CREATE, StatusCode::OK).await;
    let row: RouterRow = serde_json::from_slice(&created).unwrap();
    assert!(row.model_info.member_auto_router);
    let path = format!("/model/{}/update", row.model_id);
    let bob = r#"{"user_id":"bob","user_role":"internal_user","team_id":"research"}"#;
    model_write(&app, &path, bob, MEMBER_PATCH, StatusCode::FORBIDDEN).await;
    let blocked = r#"{"litellm_params":{"use_in_pass_through":false}}"#;
    model_write(&app, &path, ANN, blocked, StatusCode::FORBIDDEN).await;
    let limited =
        r#"{"user_id":"ann","user_role":"internal_user","team_id":"research","models":["small"]}"#;
    model_write(&app, &path, limited, MEMBER_PATCH, StatusCode::FORBIDDEN).await;
    let updated = model_write(&app, &path, ANN, MEMBER_PATCH, StatusCode::OK).await;
    let saved: RouterRow = serde_json::from_slice(&updated).unwrap();
    assert_eq!(saved.model_id, row.model_id);
    assert!(saved.model_info.member_auto_router);
    database.close().await;
}

#[tokio::test]
async fn member_writes_keep_team_key_and_catalog_restrictions() {
    let database = CatalogDatabase::open(6).await;
    let state = model_state(&database, &[]).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    let explicit = MEMBER_CREATE.replace(r#""model":"#, r#""use_in_pass_through":false,"model":"#);
    model_write(&app, "/model/new", ANN, &explicit, StatusCode::FORBIDDEN).await;
    let foreign = MEMBER_CREATE.replace("research", "foreign");
    model_write(&app, "/model/new", ANN, &foreign, StatusCode::FORBIDDEN).await;
    let restricted =
        r#"{"user_id":"ann","user_role":"internal_user","team_id":"research","models":["small"]}"#;
    let denied = StatusCode::FORBIDDEN;
    model_write(&app, "/model/new", restricted, MEMBER_CREATE, denied).await;
    let unknown = MEMBER_CREATE.replace("large", "absent");
    model_write(&app, "/model/new", ANN, &unknown, StatusCode::BAD_REQUEST).await;
    let collision = MEMBER_CREATE.replace("advisor", "small");
    model_write(&app, "/model/new", ANN, &collision, StatusCode::CONFLICT).await;
    database.close().await;
}

#[tokio::test]
async fn member_cannot_route_around_project_or_organization_limits() {
    let database = CatalogDatabase::open(6).await;
    let state = model_state(&database, &[]).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    database
        .execute(
            r#"
INSERT INTO "LiteLLM_ProjectTable" (project_id,team_id,models,created_by,updated_by)
VALUES ('budget','research',ARRAY['small'],'seed','seed');
"#,
        )
        .await;
    let project = r#"{"user_id":"ann","user_role":"internal_user","team_id":"research","project_id":"budget"}"#;
    model_write(
        &app,
        "/model/new",
        project,
        MEMBER_CREATE,
        StatusCode::FORBIDDEN,
    )
    .await;
    database.execute(r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by)
VALUES ('budget-org',100,'seed','seed');
INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,models,created_by,updated_by)
VALUES ('parent','Research Org','budget-org',ARRAY['small'],'seed','seed');
UPDATE "LiteLLM_TeamTable" SET organization_id='parent' WHERE team_id='research';
"#).await;
    model_write(
        &app,
        "/model/new",
        ANN,
        MEMBER_CREATE,
        StatusCode::FORBIDDEN,
    )
    .await;
    database.close().await;
}

#[tokio::test]
async fn locked_member_write_rechecks_team_identity_and_revoked_permission() {
    let database = CatalogDatabase::open(6).await;
    let state = model_state(&database, &[]).await;
    let teams = WriterTeamRows {
        stores: routed_stores(&state).unwrap(),
    };
    let cipher = stored_cipher(state.config.general_settings.cipher.clone());
    let context = caller_through_key_stage(ANN);
    let actor = context.principal.source_key.0.unwrap();
    let caller = TeamCaller::try_from(&actor).unwrap();
    let input = Submission {
        actor: &actor,
        body: MEMBER_CREATE.as_bytes(),
    };
    let members = Members::bind(&state, &teams.stores, &cipher, &caller, Some(&input));
    let mut team = teams.find_team("research").await.unwrap().unwrap();
    let grant = members.approve(&caller, &team, None).await.unwrap();
    grant.authorize_team(&team).await.unwrap();
    let mut other = team.clone();
    "foreign".clone_into(&mut other.fields.base.team_id);
    grant.authorize_team(&other).await.unwrap_err();
    team.fields.base.blocked = true;
    grant.authorize_team(&team).await.unwrap_err();
    team.fields.base.blocked = false;
    team.fields.base.team_member_permissions = None;
    grant.authorize_team(&team).await.unwrap_err();
    team.fields.base.team_member_permissions = Some(vec!["/auto_router/manage".to_owned()]);
    team.fields.base.members_with_roles.clear();
    grant.authorize_team(&team).await.unwrap_err();
    assert_eq!(
        members.failure().unwrap().rejection().unwrap().status,
        StatusCode::FORBIDDEN
    );
    database.close().await;
}

#[tokio::test]
async fn member_policy_cannot_reuse_another_callers_key() {
    let database = CatalogDatabase::open(4).await;
    let state = model_state(&database, &[]).await;
    let teams = WriterTeamRows {
        stores: routed_stores(&state).unwrap(),
    };
    let team = teams.find_team("research").await.unwrap().unwrap();
    let cipher = stored_cipher(state.config.general_settings.cipher.clone());
    let context = caller_through_key_stage(ANN);
    let input = Submission {
        actor: context.principal.source_key.0.as_ref().unwrap(),
        body: MEMBER_CREATE.as_bytes(),
    };
    let caller = TeamCaller::try_from(input.actor).unwrap();
    let missing = Members::bind(&state, &teams.stores, &cipher, &caller, None);
    let absent = missing.approve(&caller, &team, None).await;
    assert!(
        matches!(absent, Err(error) if matches!(error.as_ref(), MemberRouterError::TeamDenied))
    );
    let mut other = caller.clone();
    other.user_id = Some("bob".to_owned());
    let bound = Members::bind(&state, &teams.stores, &cipher, &caller, Some(&input));
    let swapped = bound.approve(&other, &team, None).await;
    assert!(
        matches!(swapped, Err(error) if matches!(error.as_ref(), MemberRouterError::TeamDenied))
    );
    let members = Members::bind(&state, &teams.stores, &cipher, &other, Some(&input));
    let outcome = members.approve(&other, &team, None).await;
    assert!(
        matches!(outcome, Err(error) if matches!(error.as_ref(), MemberRouterError::TeamDenied))
    );
    assert_eq!(
        members.failure().unwrap().rejection().unwrap().status,
        StatusCode::FORBIDDEN
    );
    database.close().await;
}

#[tokio::test]
async fn member_project_write_uses_one_connection() {
    let database = CatalogDatabase::open(1).await;
    let state = model_state(&database, &[]).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    database
        .execute(
            r#"
INSERT INTO "LiteLLM_ProjectTable" (project_id,team_id,models,created_by,updated_by)
VALUES ('both','research',ARRAY['small','large'],'seed','seed');
"#,
        )
        .await;
    let project =
        r#"{"user_id":"ann","user_role":"internal_user","team_id":"research","project_id":"both"}"#;
    let created = model_write(&app, "/model/new", project, MEMBER_CREATE, StatusCode::OK).await;
    let row: RouterRow = serde_json::from_slice(&created).unwrap();
    let path = format!("/model/{}/update", row.model_id);
    model_write(&app, &path, project, MEMBER_PATCH, StatusCode::OK).await;
    database.close().await;
}

#[tokio::test]
async fn member_budget_narrowed_after_approval_blocks_the_write() {
    let database = CatalogDatabase::open(3).await;
    let state = model_state(&database, &[]).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    database
        .execute(
            r#"
INSERT INTO "LiteLLM_BudgetTable" (budget_id,allowed_models,created_by,updated_by)
VALUES ('ann-budget',ARRAY['small','large'],'seed','seed');
UPDATE "LiteLLM_TeamMembership" SET budget_id='ann-budget' WHERE user_id='ann';
"#,
        )
        .await;
    let status = StatusCode::FORBIDDEN;
    let write = model_write(&app, "/model/new", ANN, MEMBER_CREATE, status);
    let narrow = r#"UPDATE "LiteLLM_BudgetTable" SET allowed_models=ARRAY['small'] WHERE budget_id='ann-budget'"#;
    change_before_lock(&database, write, narrow, || {}).await;
    // The next initial check must also see the narrower budget before it can hit a name conflict.
    let collision = MEMBER_CREATE.replace("advisor", "small");
    model_write(&app, "/model/new", ANN, &collision, status).await;
    let client = database.pool.session().await.unwrap();
    let rows = client
        .query(r#"SELECT model_id FROM "LiteLLM_ProxyModelTable""#, &[])
        .await
        .unwrap();
    assert!(rows.is_empty());
    drop(client);
    database.close().await;
}

#[rstest]
#[case::revoked(r#"UPDATE "LiteLLM_TeamTable" SET team_member_permissions=ARRAY[]::text[] WHERE team_id='research'"#,StatusCode::FORBIDDEN)]
#[case::removed(
    r#"UPDATE "LiteLLM_TeamTable" SET members_with_roles='[]'::jsonb WHERE team_id='research'"#,
    StatusCode::FORBIDDEN
)]
#[case::still_allowed("SELECT 1", StatusCode::CONFLICT)]
#[tokio::test]
async fn locked_team_check_precedes_revision_conflicts(
    #[case] change: &str,
    #[case] status: StatusCode,
) {
    let (database, app, path) = edit_target().await;
    let write = model_write(&app, &path, ANN, MEMBER_PATCH, status);
    let sql = format!(
        r#"UPDATE "LiteLLM_ProxyModelTable" SET updated_at=updated_at+interval '1 day'; {change}"#
    );
    change_before_lock(&database, write, &sql, || {}).await;
    database.close().await;
}

#[rstest]
#[case::initial(false)]
#[case::locked(true)]
#[tokio::test]
async fn member_patch_dependency_query_failure_is_an_internal_error(#[case] locked: bool) {
    let (database, app, path) = edit_target().await;
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    let write = model_write(&app, &path, ANN, MEMBER_PATCH, status);
    let outage = r#"ALTER TABLE "LiteLLM_TeamMembership" RENAME TO missing_membership"#;
    let response = if locked {
        change_before_lock(&database, write, outage, || {}).await
    } else {
        database.execute(outage).await;
        write.await
    };
    let failure: ProxyFailure = serde_json::from_slice(&response).unwrap();
    assert_eq!(failure.error.kind.as_deref(), Some("internal_server_error"));
    assert_eq!(failure.error.code.as_deref(), Some("500"));
    database.close().await;
}

#[tokio::test]
async fn member_create_reserves_only_live_config_and_current_database_names() {
    let database = CatalogDatabase::open(3).await;
    let state = model_state(&database, &[]).await;
    let router = state.shared.router.get().unwrap();
    let app = routes::tests::router(state, Router::new(), Router::new());
    let write = model_write(&app, "/model/new", ANN, MEMBER_CREATE, StatusCode::CONFLICT);
    change_before_lock(&database, write, "SELECT 1", || {
        let mut snapshot = router.catalog.write().unwrap();
        let models = &mut Arc::make_mut(&mut snapshot).models;
        let mut configured = models.first().unwrap().clone();
        "advisor".clone_into(&mut configured.model_name);
        models.push(configured);
    })
    .await;
    {
        let mut snapshot = router.catalog.write().unwrap();
        let models = &mut Arc::make_mut(&mut snapshot).models;
        let stale = models.last_mut().unwrap();
        stale
            .model_info
            .insert("db_model".to_owned(), Json::Bool(true));
    }
    model_write(&app, "/model/new", ANN, MEMBER_CREATE, StatusCode::OK).await;
    model_write(&app, "/model/new", ANN, MEMBER_CREATE, StatusCode::CONFLICT).await;
    database.close().await;
}

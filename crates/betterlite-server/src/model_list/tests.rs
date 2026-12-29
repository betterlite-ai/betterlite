#![cfg(test)]
use super::live::Sources;
use super::model_routes;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::proxy_logging::state::CallbackEntry;
use crate::routes::tests::{empty_config, router, state_for};
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;
use crate::state::auth_key_lookup::tests::{config as database_config, database};
use crate::state::auth_model_lists::deployments::RouterListing;
use crate::state::shared::routed_stores;
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::routing::get;
use axum::{Extension, Router, serve};
use betterlite_auth::auth_context_sources::claude::RouterNames as _;
use betterlite_auth::auth_model_lists::wildcard::DeploymentLookup as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::cooldown_state::health::{HealthSnapshot, HealthState};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::model_listing::access::ListingRouter as _;
use betterlite_server_management::model_listing::info::ModelInfoSource as _;
use rstest::rstest;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;
const CONFIG: &str = "model_list:
  - {model_name: oracle-shared, litellm_params: {model: openai/oracle-first}}
  - {model_name: oracle-azure, litellm_params: {model: azure/oracle-azure}}
  - {model_name: oracle-shared, litellm_params: {model: azure/oracle-second}}
  - {model_name: oracle-bare, litellm_params: {model: gpt-4o-mini}}
";
const WILDCARD: &str = "model_list: [{model_name: openai/*, litellm_params: {model: openai/*}}]";
const LIST: &str = concat!(
    r#"{"data":[{"id":"oracle-shared","object":"model","created":1677610602,"owned_by":"openai"},"#,
    r#"{"id":"oracle-azure","object":"model","created":1677610602,"owned_by":"openai"},"#,
    r#"{"id":"oracle-bare","object":"model","created":1677610602,"owned_by":"openai","mode":"chat","max_input_tokens":128000,"max_output_tokens":16384}],"object":"list"}"#
);
const BOOL_ISSUE: &str = r#""msg":"not a boolean","type":"bool_parsing"}"#;
async fn send(config: &str, uri: &str, header: &str) -> (u16, String) {
    // a loaded Config is large, so it drops here instead of sitting in this future across the await
    let call = {
        let loader = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        };
        let document = loader.load(config).unwrap();
        let application = router(installed(&document), Router::new(), Router::new());
        let request = Request::get(uri).header(header, "2023-06-01");
        application.oneshot(request.body(Body::empty()).unwrap())
    };
    let response = call.await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}
#[rstest]
#[case::v1("/v1/models", LIST)]
#[case::bare("/models", LIST)]
#[case::expanded_scope("/models?scope=expand", LIST)]
#[case::flags_without_effect(
    "/v1/models?return_wildcard_routes=YES&include_model_access_groups=1&healthy_only=on&team_id=t",
    LIST
)]
#[case::last_repeated_value(
    "/v1/models?scope=x&scope=expand&include_metadata=1&include_metadata=f",
    LIST
)]
#[case::only_access_groups(
    "/v1/models?only_model_access_groups=TRUE",
    r#"{"data":[],"object":"list"}"#
)]
#[case::first_deployment(
    "/v1/models/oracle-shared",
    r#"{"id":"oracle-shared","object":"model","created":1677610602,"owned_by":"openai"}"#
)]
#[case::provider_prefix(
    "/models/oracle-azure?healthy_only=false",
    r#"{"id":"oracle-azure","object":"model","created":1677610602,"owned_by":"azure"}"#
)]
#[case::retrieve_ignores_list_flags(
    "/v1/models/oracle-azure?scope=invalid&include_metadata=bad&only_model_access_groups=true",
    r#"{"id":"oracle-azure","object":"model","created":1677610602,"owned_by":"azure"}"#
)]
#[tokio::test]
async fn model_list_names_each_group_once_in_config_order(#[case] uri: &str, #[case] body: &str) {
    assert_eq!(send(CONFIG, uri, "x-other").await, (200, body.to_owned()));
}
#[rstest]
#[case::unknown_model(
    "/v1/models/missing",
    404,
    "The model `missing` does not exist or is not accessible"
)]
#[case::comma_list(
    "/models/a,b",
    404,
    "The following model(s) do not exist or are not accessible: a, b"
)]
#[case::bad_scope("/v1/models?scope=nope", 400, "scope must be expand, got nope")]
#[case::metadata(
    "/v1/models?include_metadata=true&fallback_type=bogus",
    400,
    "Invalid fallback_type. Must be one of: ['general', 'context_window', 'content_policy']"
)]
#[tokio::test]
async fn model_list_errors_match_litellm_status(
    #[case] uri: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let body = format!(r#"{{"detail":"{detail}"}}"#);
    assert_eq!(send(CONFIG, uri, "x-other").await, (status, body));
}
#[rstest]
#[case::list(
    "/v1/models?healthy_only=%20true&include_metadata=&return_wildcard_routes=x&scope=nope",
    &format!(
        r#"{{"detail":[{{"loc":["query","return_wildcard_routes"],{BOOL_ISSUE},{{"loc":["query","include_metadata"],{BOOL_ISSUE},{{"loc":["query","healthy_only"],{BOOL_ISSUE}]}}"#
    )
)]
#[case::one_model(
    "/v1/models/oracle-missing?healthy_only=2&include_metadata=bad",
    &format!(r#"{{"detail":[{{"loc":["query","healthy_only"],{BOOL_ISSUE}]}}"#)
)]
#[tokio::test]
async fn model_list_flags_parse_like_pydantic(#[case] uri: &str, #[case] body: &str) {
    assert_eq!(send(CONFIG, uri, "x-other").await, (422, body.to_owned()));
}
#[tokio::test]
async fn full_listing_anthropic_format() {
    let (status, body) = send(CONFIG, "/v1/models", "anthropic-version").await;
    assert_eq!(status, 200);
    assert!(body.contains(r#""first_id":"oracle-shared","last_id":"oracle-bare""#));
    assert!(body.contains(r#""has_more":false"#));
}

fn installed(config: &Config) -> Arc<ServerState> {
    let state = state_for(config);
    assert!(
        state
            .shared
            .router
            .install_from_config(config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

#[derive(Deserialize)]
struct Listed {
    object: String,
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
}

fn ids(bytes: &[u8]) -> Vec<String> {
    let response: Listed = serde_json::from_slice(bytes).unwrap();
    assert_eq!(response.object, "list");
    response.data.into_iter().map(|row| row.id).collect()
}

#[rstest]
#[case::v1("/v1/models", false)]
#[case::bare("/models", false)]
#[case::literal("/models?return_wildcard_routes=true", true)]
#[tokio::test]
async fn lists_openai_catalog(#[case] path: &str, #[case] literal: bool) {
    let (status, body) = send(WILDCARD, path, "x-other").await;
    assert_eq!(status, 200);
    let mut catalog = ProviderModelSets::default();
    catalog.add_known_models(&BundledCatalog::default().get());
    let openai = &catalog.models_by_provider["openai"];
    assert!(openai.contains("gpt-4o"));
    let mut expected = Vec::new();
    if literal {
        expected.push("openai/*".to_owned());
    }
    expected.extend(openai.iter().map(|model| {
        if model.starts_with("openai") {
            model.clone()
        } else {
            format!("openai/{model}")
        }
    }));
    assert_eq!(ids(body.as_bytes()), expected);
}

#[rstest]
#[case::ordinary("/models", &["azure/Azure-LLM"])]
#[case::expanded("/v1/models?scope=expand&return_wildcard_routes=true", &["*", "azure/Azure-LLM"])]
#[tokio::test]
async fn lists_bare_wildcard_rows(#[case] path: &str, #[case] expected: &[&str]) {
    let state = state_for(&empty_config());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts
        .entries
        .push(stored("*", "azure/*", r#"{"id":"wildcard"}"#));
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let call = request(path, r#"{"user_role":"proxy_admin"}"#);
    let (status, body) = answer(state, call).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), expected);
}

const GRANTS: &str = "
model_list:
  - model_name: public
    model_info: {access_groups: [first, shared]}
    litellm_params: {model: openai/gpt-4o}
  - model_name: protected
    model_info: {access_groups: [shared]}
    litellm_params: {model: openai/gpt-4o-mini}
";

async fn as_caller(request: Request<Body>) -> Vec<String> {
    let call = {
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(GRANTS)
        .unwrap();
        let app = model_routes(&config.model_list).layer(Extension(installed(&config)));
        app.oneshot(request)
    };
    let response = call.await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    ids(&bytes)
}

#[rstest]
#[case::key_first("/models", r#"{"models":["public"],"team_models":["protected"]}"#, &["public"])]
#[case::team_only("/v1/models", r#"{"team_models":["protected"]}"#, &["protected"])]
#[case::team_grant("/models", r#"{"models":["all-team-models"],"team_models":["protected"]}"#, &["protected"])]
#[case::access_grant("/models", r#"{"models":["first"]}"#, &["public"])]
#[case::include("/models?include_model_access_groups=true", "{}", &["public", "protected", "first", "shared"])]
#[case::only("/v1/models?include_model_access_groups=true&only_model_access_groups=true", "{}", &["first", "shared"])]
#[case::no_expansion("/models?scope=expand", r#"{"user_role":"internal_user","models":["public"]}"#, &["public"])]
#[case::admin_no_scope("/models", r#"{"user_role":"proxy_admin","models":["public"]}"#, &["public"])]
#[case::admin_expansion("/v1/models?scope=expand", r#"{"user_role":"proxy_admin","models":["public"],"team_models":["public"]}"#, &["public","protected"])]
#[case::wildcard_key("/models?return_wildcard_routes=true", r#"{"models":["unknown/*"]}"#, &["unknown/*"])]
#[case::no_default("/models", r#"{"models":["no-default-models"]}"#, &[])]
#[tokio::test]
async fn honors_caller_grants(#[case] path: &str, #[case] fields: &str, #[case] expected: &[&str]) {
    let caller =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap();
    let request = Request::get(path)
        .extension(caller)
        .body(Body::empty())
        .unwrap();
    assert_eq!(as_caller(request).await, expected);
}

#[tokio::test]
async fn reads_projected_key_grants() {
    let mut context = master_caller();
    let fields = serde_json::from_str(r#"{"models":["protected"]}"#).unwrap();
    context.principal.source_key.0 =
        Some(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap());
    let request = Request::get("/models")
        .extension(context)
        .body(Body::empty())
        .unwrap();
    assert_eq!(as_caller(request).await, ["protected"]);
}

#[tokio::test]
async fn public_list_skips_inference() {
    let config = format!(
        "{CONFIG}general_settings: {{master_key: sk-secret, public_routes: [/v1/models]}}\nenvironment_variables: {{OPENAI_API_KEY: test-key}}\n"
    );
    assert_eq!(
        send(&config, "/v1/models", "x-other").await,
        (200, LIST.to_owned())
    );
}

#[tokio::test]
async fn infers_provider_from_keys() {
    let config = format!(
        "{CONFIG}general_settings: {{infer_model_from_keys: true}}\nenvironment_variables: {{OPENAI_API_KEY: test-key}}\n"
    );
    let (status, body) = send(&config, "/models", "x-other").await;
    assert_eq!(status, 200);
    let names = ids(body.as_bytes());
    assert!(names.iter().any(|name| name == "gpt-4o"));
}

const LIVE: &str = "
model_list:
  - {model_name: mixed, litellm_params: {model: openai/gpt-4o-mini}}
router_settings:
  fallbacks: [{stored: [backup]}]
  context_window_fallbacks: [{stored: [long]}]
";

fn stored(name: &str, model: &str, fields: &str) -> ModelEntry {
    let mut info: JsonObject = serde_json::from_str(fields).unwrap();
    info.insert("db_model".to_owned(), Json::Bool(true));
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    ModelEntry {
        model_name: name.to_owned(),
        litellm_params: params,
        model_info: info,
        extra: JsonObject::new(),
    }
}

fn live_state() -> Arc<ServerState> {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(LIVE).unwrap();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries.extend([
        stored("paused", "openai/gpt-4o", r#"{"id":"one","blocked":true}"#),
        stored("paused", "azure/other", r#"{"id":"two","blocked":true}"#),
        stored("mixed", "azure/other", r#"{"id":"three","blocked":true}"#),
        stored(
            "stored",
            "azure/other",
            r#"{"id":"four","display_name":"Stored model","access_groups":["db"],"base_model":"gpt-4o-mini","mode":"embedding"}"#,
        ),
        stored("gpt-4o", "gpt-4o", r#"{"id":"five"}"#),
        stored(
            "private",
            "openai/gpt-4o",
            r#"{"id":"six","discoverable":false}"#,
        ),
        stored(
            "model_name_red_chat",
            "azure/chat",
            r#"{"id":"seven","team_id":"red","team_public_model_name":"chat"}"#,
        ),
    ]);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

async fn answer(state: Arc<ServerState>, request: Request<Body>) -> (u16, String) {
    let app = model_routes(&state.config.model_list).layer(Extension(state));
    let response = app.oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn request(path: &str, fields: &str) -> Request<Body> {
    let caller =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap();
    Request::get(path)
        .extension(caller)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn full_listing_master_expand() {
    let call = Request::get("/v1/models?scope=expand&include_model_access_groups=true")
        .extension(master_caller())
        .body(Body::empty())
        .unwrap();
    let (status, body) = answer(live_state(), call).await;
    assert_eq!(status, 200);
    assert_eq!(
        ids(body.as_bytes()),
        ["mixed", "stored", "gpt-4o", "private", "db"]
    );
}

#[rstest]
#[case::ordinary("/models","{}", &["mixed","stored","gpt-4o"])]
#[case::restricted("/models?scope=expand",r#"{"user_role":"internal_user","models":["mixed","paused"]}"#,&["mixed"])]
#[case::admin("/models?scope=expand",r#"{"user_role":"proxy_admin","models":["mixed"],"aliases":{"other":"mixed"}}"#,&["mixed","stored","gpt-4o","private"])]
#[case::key_alias("/models",r#"{"models":["stored","paused"],"aliases":{"alias":"stored","disabled":"paused"}}"#,&["stored","alias"])]
#[case::team("/models",r#"{"team_id":"red","team_models":["model_name_red_chat"],"team_model_aliases":{"alias":"chat"}}"#,&["chat","alias"])]
#[case::other_team("/models?team_id=blue",r#"{"team_id":"red","models":["stored"],"team_model_aliases":{"alias":"stored"}}"#,&["stored"])]
#[case::groups("/models",r#"{"models":["db"]}"#,&["stored"])]
#[tokio::test]
async fn full_listing_visible_names(
    #[case] path: &str,
    #[case] fields: &str,
    #[case] expected: &[&str],
) {
    let (status, body) = answer(live_state(), request(path, fields)).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), expected);
}

#[rstest]
#[case::partial("mixed", "{}", "mixed", "openai")]
#[case::infer("gpt-4o", "{}", "gpt-4o", "openai")]
#[case::direct("private", "{}", "private", "openai")]
#[case::hidden_alias("private", r#"{"aliases":{"private":"stored"}}"#, "private", "azure")]
#[case::listed_wins("mixed", r#"{"aliases":{"mixed":"stored"}}"#, "mixed", "openai")]
#[case::key_alias("alias", r#"{"aliases":{"alias":"stored"}}"#, "alias", "azure")]
#[case::team("chat", r#"{"models":["model_name_red_chat"]}"#, "chat", "azure")]
#[case::internal(
    "model_name_red_chat",
    r#"{"models":["model_name_red_chat"]}"#,
    "chat",
    "azure"
)]
#[tokio::test]
async fn full_listing_retrieve(
    #[case] name: &str,
    #[case] fields: &str,
    #[case] id: &str,
    #[case] provider: &str,
) {
    let path = format!("/v1/models/{name}?include_metadata=true&fallback_type=bad");
    let (status, body) = answer(live_state(), request(&path, fields)).await;
    assert_eq!(status, 200);
    assert!(body.contains(&format!(r#""id":"{id}""#)));
    assert!(body.contains(&format!(r#""owned_by":"{provider}""#)));
    assert!(!body.contains("metadata"));
}

#[rstest]
#[case::paused("paused", "{}", "not accessible")]
#[case::paused_alias("alias", r#"{"aliases":{"alias":"paused"}}"#, "not accessible")]
#[case::unavailable("stored", r#"{"models":["mixed"]}"#, "not accessible")]
#[case::no_deployment(
    "absent",
    r#"{"models":["absent"]}"#,
    "not found in router configuration"
)]
#[case::other_team("chat", "{}", "not accessible")]
#[tokio::test]
async fn full_listing_not_found(#[case] name: &str, #[case] fields: &str, #[case] detail: &str) {
    let path = format!("/models/{name}?scope=expand");
    let (status, body) = answer(live_state(), request(&path, fields)).await;
    assert_eq!(status, 404);
    assert!(body.contains(detail));
}

#[tokio::test]
async fn full_listing_unknown_provider() {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(LIVE).unwrap();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    // Admission also sees the explicit provider, but retrieval has only the upstream model name.
    let mut entry = stored("custom", "unmapped-upstream", r#"{"id":"custom-id"}"#);
    entry.litellm_params.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("openai".to_owned()),
    );
    parts.entries.push(entry);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let (status, body) = answer(state, request("/v1/models/custom", "{}")).await;
    assert_eq!(status, 400);
    assert!(body.starts_with(r#"{"detail":"LLM Provider NOT provided."#));
    assert!(body.contains("unmapped-upstream"));
}

#[tokio::test]
async fn full_listing_no_router() {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(LIVE).unwrap();
    let state = state_for(&config);
    let (status, body) = answer(Arc::clone(&state), request("/models", "{}")).await;
    assert_eq!(status, 200);
    assert!(ids(body.as_bytes()).is_empty());
    let call = request("/models/mixed", r#"{"models":["mixed"]}"#);
    assert_eq!(
        answer(state, call).await,
        (500, r#"{"detail":"Router not initialized"}"#.to_owned())
    );
}

#[tokio::test]
async fn full_listing_configured_mode_overrides_base_model() {
    let state = live_state();
    let live = RouterListing::current(&state.shared.router).unwrap();
    let info = live.listing_info("stored").unwrap();
    assert_eq!(info.cost_map_keys, ["gpt-4o-mini"]);
    let sources = Sources {
        state: &state,
        live: Some(&live),
    };
    let base = sources.model_info("gpt-4o-mini").unwrap().unwrap();
    assert_eq!(base.get("mode"), Some(&Json::Text("chat".to_owned())));
    assert_eq!(live.configured_mode("stored").as_deref(), Some("embedding"));
    assert_eq!(live.configured_mode("absent"), None);

    let (status, body) = answer(state, request("/v1/models/stored", "{}")).await;
    assert_eq!(status, 200);
    assert!(body.contains(r#""mode":"embedding""#));
}

#[rstest]
#[case::general("", 200, "backup")]
#[case::context("&fallback_type=context_window", 200, "long")]
#[case::bad("&fallback_type=bogus", 400, "")]
#[tokio::test]
async fn full_listing_metadata(
    #[case] suffix: &str,
    #[case] expected: u16,
    #[case] fallback: &str,
) {
    let path = format!("/models?include_metadata=true{suffix}");
    let call = request(
        &path,
        r#"{"models":["stored"],"aliases":{"alias":"stored"}}"#,
    );
    let (status, body) = answer(live_state(), call).await;
    assert_eq!(status, expected);
    if expected == 200 {
        let block = format!(r#""metadata":{{"fallbacks":["{fallback}"]}}"#);
        assert_eq!(body.matches(&block).count(), 2);
        assert_eq!(body.matches(r#""mode":"embedding""#).count(), 2);
    }
}

#[rstest]
#[case::normal("standard", "{}", "gpt-4o")]
#[case::claude("claude-cli/1.0", "{}", "claude-router-6770742d346f")]
#[case::collision(
    "claude-code/1.0",
    r#"{"router_settings":{"model_group_alias":{"claude-router-6770742d346f":"stored"}}}"#,
    "gpt-4o"
)]
#[case::same_team(
    "claude-cli/1.0",
    r#"{"team_id":"red","team_model_aliases":{"claude-router-6770742d346f":"stored"}}"#,
    "gpt-4o"
)]
#[case::admin(
    "claude-code/1.0",
    r#"{"user_role":"proxy_admin"}"#,
    "claude-router-6770742d346f"
)]
#[tokio::test]
async fn full_listing_display_names(
    #[case] agent: &str,
    #[case] fields: &str,
    #[case] listed: &str,
) {
    let mut call = request("/models?scope=expand", fields);
    call.headers_mut()
        .insert("anthropic-version", "2023-06-01".parse().unwrap());
    call.headers_mut()
        .insert("user-agent", agent.parse().unwrap());
    let (status, body) = answer(live_state(), call).await;
    assert_eq!(status, 200);
    assert!(body.contains(r#""display_name":"Stored model""#));
    assert!(body.contains(&format!(r#""id":"{listed}""#)));
    assert_eq!(
        body.contains(r#""source_model":"gpt-4o""#),
        agent != "standard"
    );
}

#[tokio::test]
async fn full_listing_missing_display_name() {
    let mut call = request("/models", r#"{"models":["absent","stored"]}"#);
    call.headers_mut()
        .insert("anthropic-version", "2023-06-01".parse().unwrap());
    let (status, body) = answer(live_state(), call).await;
    assert_eq!(status, 200);
    assert!(body.contains(r#""display_name":"absent""#));
    assert!(body.contains(r#""display_name":"Stored model""#));
}

#[tokio::test]
async fn full_listing_health() {
    let state = live_state();
    let verdict = HealthState {
        is_healthy: false,
        timestamp: wall_clock()(),
        reason: "probe failed".to_owned(),
    };
    let snapshot = HealthSnapshot::from([("four".to_owned(), verdict)]);
    let runtime = state.token_limits.as_ref().unwrap();
    runtime.health.set_states(&snapshot).await.unwrap();
    let call = request("/models?healthy_only=true", "{}");
    let (status, body) = answer(Arc::clone(&state), call).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["mixed", "gpt-4o"]);
    let retrieve = request("/models/stored?healthy_only=true", "{}");
    assert_eq!(answer(Arc::clone(&state), retrieve).await.0, 404);
    let default_list = answer(Arc::clone(&state), request("/models", "{}")).await;
    let unfiltered = request("/models?healthy_only=false", "{}");
    assert_eq!(answer(Arc::clone(&state), unfiltered).await, default_list);
    assert_eq!(
        ids(default_list.1.as_bytes()),
        ["mixed", "stored", "gpt-4o"]
    );
    let explicit = request("/models/stored?healthy_only=false", "{}");
    assert_eq!(answer(Arc::clone(&state), explicit).await.0, 200);
    assert_eq!(answer(state, request("/models/stored", "{}")).await.0, 200);
}

#[tokio::test]
async fn full_listing_team_admin() {
    let fixture = database().await;
    let state = installed(&database_config(Some(&fixture.options.url)));
    let stores = routed_stores(&state).unwrap();
    let client = stores.writer.session().await.unwrap();
    client.batch_execute(r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams) VALUES ('owner','internal_user',ARRAY['red']);
        INSERT INTO "LiteLLM_TeamTable" (team_id,members_with_roles) VALUES ('red','[{"user_id":"owner","role":"admin"}]');
    "#).await.unwrap();
    drop(client);
    drop(stores);
    let auth = r#"{"user_id":"owner","user_role":"internal_user","models":["private"]}"#;
    let (status, body) = answer(state, request("/models?scope=expand", auth)).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["seeded-model"]);
    fixture.close_async().await.unwrap();
}

fn team_listing_state(config: &mut Config, base: &str) -> Arc<ServerState> {
    config.sections.available_models.check_provider_endpoint = true;
    let state = state_for(config);
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    for (name, info) in [
        ("ollama/*", r#"{"id":"*"}"#),
        ("lemonade/*", r#"{"id":"second"}"#),
    ] {
        let mut row = stored(name, name, info);
        row.litellm_params
            .insert("api_base".to_owned(), Json::Text(base.to_owned()));
        parts.entries.push(row);
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[tokio::test(flavor = "multi_thread")]
async fn full_listing_team_snapshot() {
    let seed = r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams) VALUES ('member','internal_user',ARRAY['red']);
        INSERT INTO "LiteLLM_TeamTable" (team_id,models,members_with_roles) VALUES ('red',ARRAY['ollama/*'],'[]');
    "#;
    let change = r#"UPDATE "LiteLLM_TeamTable" SET models=ARRAY['lemonade/*'] WHERE team_id='red'"#;
    let call = request("/models?team_id=red", r#"{"user_id":"member"}"#);
    assert_eq!(
        change_while_pending(seed, call, change).await,
        ["ollama/llama3.1"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn full_listing_agent_revocation() {
    let seed = r#"
        INSERT INTO "LiteLLM_AccessGroupTable" (access_group_id,access_group_name,access_model_names)
        VALUES ('readers','Readers',ARRAY['seeded-model','ollama/llama3.1']);
        INSERT INTO "LiteLLM_AgentsTable" (agent_id,agent_name,agent_card_params,created_by,updated_by,access_group_ids)
        VALUES ('bot','bot','{}'::jsonb,'creator','creator',ARRAY['readers']);
    "#;
    let change = r#"UPDATE "LiteLLM_AccessGroupTable" SET access_model_names=ARRAY['seeded-model'] WHERE access_group_id='readers'"#;
    let call = request(
        "/models",
        r#"{"agent_id":"bot","models":["seeded-model","ollama/*"]}"#,
    );
    assert_eq!(
        change_while_pending(seed, call, change).await,
        ["seeded-model"]
    );
}

async fn change_while_pending(seed: &str, call: Request<Body>, change: &str) -> Vec<String> {
    let fixture = database().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut config = database_config(Some(&fixture.options.url));
    let state = team_listing_state(&mut config, &base);
    let stores = routed_stores(&state).unwrap();
    stores
        .writer
        .session()
        .await
        .unwrap()
        .batch_execute(seed)
        .await
        .unwrap();
    let (observed, release, mut server) = hold_tags(listener);
    let mut calls = JoinSet::new();
    calls.spawn(answer(state, call));
    timeout(Duration::from_secs(5), observed.notified())
        .await
        .unwrap();
    stores
        .writer
        .session()
        .await
        .unwrap()
        .batch_execute(change)
        .await
        .unwrap();
    release.notify_one();
    let (status, body) = calls.join_next().await.unwrap().unwrap();
    assert_eq!(status, 200);
    server.shutdown().await;
    drop(stores);
    fixture.close_async().await.unwrap();
    ids(body.as_bytes())
}

fn hold_tags(listener: TcpListener) -> (Arc<Notify>, Arc<Notify>, JoinSet<()>) {
    let arrived = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let observed = Arc::clone(&arrived);
    let release = Arc::clone(&resume);
    let app = Router::new().route(
        "/api/tags",
        get(move || async move {
            arrived.notify_one();
            resume.notified().await;
            r#"{"models":[{"name":"llama3.1"}]}"#
        }),
    );
    let mut server = JoinSet::new();
    server.spawn(async move { serve(listener, app).await.unwrap() });
    (observed, release, server)
}

#[tokio::test]
async fn full_listing_live_catalog() {
    let source =
        format!("{CONFIG}router_settings: {{model_group_alias: {{shortcut: oracle-bare}}}}\n");
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let state = installed(&config);
    let live = RouterListing::current(&state.shared.router).unwrap();
    let groups = RouterListing::groups(&live.router);
    let deployments = groups.model_rows("oracle-shared", None).unwrap();
    assert_eq!(deployments.len(), 2);
    assert_eq!(live.model_rows("oracle-shared", None).unwrap(), deployments);
    assert_eq!(
        live.model_group_alias("shortcut").as_deref(),
        Some("oracle-bare")
    );
    assert_eq!(live.model_group_alias("other"), None);
    assert!(live.model_group_alias_contains("shortcut"));
    assert!(!live.model_group_alias_contains("other"));
    assert_eq!(
        live.listing_info("oracle-bare").unwrap().cost_map_keys,
        ["gpt-4o-mini"]
    );
    let sources = Sources {
        state: &state,
        live: Some(&live),
    };
    assert!(
        sources
            .model_info("gpt-4o-mini")
            .unwrap()
            .unwrap()
            .contains_key("mode")
    );
    let generalized = serde_json::from_str(r#"{"key":"claude-new-99"}"#).unwrap();
    assert!(sources.is_generalized(&generalized));
    assert!(!sources.is_generalized(&JsonObject::new()));
}

#[tokio::test]
async fn full_listing_routing_names() {
    let state = live_state();
    let live = RouterListing::current(&state.shared.router).unwrap();
    let rows = live.model_rows("chat", Some("red")).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model(), "azure/chat");
    assert!(live.model_rows("chat", Some("blue")).unwrap().is_empty());
    assert!(live.has_model_id("five"));
    assert!(!live.has_model_id("absent"));
    assert_eq!(live.candidate_model_ids_for_route("stored", None), ["four"]);
    assert!(
        live.candidate_model_ids_for_route("absent", None)
            .is_empty()
    );
    let auth = r#"{"team_id":"red","team_model_aliases":{"claude-router-6770742d346f":"stored"}}"#;
    let mut call = request("/models?team_id=blue", auth);
    call.headers_mut()
        .insert("anthropic-version", "2023-06-01".parse().unwrap());
    call.headers_mut()
        .insert("x-gateway-client", "claude-code".parse().unwrap());
    let (status, body) = answer(state, call).await;
    assert_eq!(status, 200);
    assert!(body.contains(r#""id":"claude-router-6770742d346f""#));
}

struct HideStored;

#[async_trait]
impl ProxyCallback for HideStored {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: true,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &'static str {
        "hide-stored"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn filter_listed_models(
        &self,
        _caller: &UserAPIKeyAuth,
        mut model_names: Vec<String>,
    ) -> Result<Vec<String>, ProxyHookError> {
        assert!(!model_names.iter().any(|id| id == "paused" || id == "short"));
        model_names.retain(|name| name != "stored");
        Ok(model_names)
    }
}

#[tokio::test]
async fn full_listing_callbacks() {
    let state = live_state();
    let filter = CallbackEntry::Built(Arc::new(HideStored));
    state
        .shared
        .proxy_logging
        .callbacks
        .write()
        .unwrap()
        .push(filter);
    let auth = r#"{"aliases":{"short":"stored"}}"#;
    let (status, body) = answer(Arc::clone(&state), request("/models", auth)).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["mixed", "gpt-4o"]);
    let admin = request("/models?scope=expand", r#"{"user_role":"proxy_admin"}"#);
    let (expanded, all) = answer(Arc::clone(&state), admin).await;
    assert_eq!(expanded, 200);
    assert_eq!(ids(all.as_bytes()), ["mixed", "gpt-4o", "private"]);
    assert_eq!(answer(state, request("/models/short", auth)).await.0, 404);
}

// oracle-down's one deployment and one of oracle-up's two fail their probe
const HEALTH: &str = "model_list:
  - {model_name: oracle-down, litellm_params: {model: openai/oracle-down}, model_info: {id: id-down}}
  - {model_name: oracle-up, litellm_params: {model: azure/oracle-up}, model_info: {id: id-up}}
  - {model_name: oracle-up, litellm_params: {model: azure/oracle-spare}, model_info: {id: id-spare}}
";
const PROXY_WIDE: &str = "general_settings: {model_list_healthy_only: true}\n";
const POLICY: &str = "router_settings: {allowed_fails_policy: {RateLimitErrorAllowedFails: 3}}\n";

async fn send_unhealthy(settings: &str, uri: &str) -> (u16, String) {
    let state = {
        let loader = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        };
        let config = loader.load(&format!("{HEALTH}{settings}")).unwrap();
        installed(&config)
    };
    let failed = HealthState {
        is_healthy: false,
        timestamp: wall_clock()(),
        reason: String::from("probe failed"),
    };
    let snapshot = HealthSnapshot::from([
        (String::from("id-down"), failed.clone()),
        (String::from("id-up"), failed),
    ]);
    let runtime = state.token_limits.as_ref().unwrap();
    runtime.health.set_states(&snapshot).await.unwrap();
    let request = Request::get(uri).body(Body::empty()).unwrap();
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[rstest]
#[case::flag_hides_the_down_group("", "/v1/models?healthy_only=true", &["oracle-up"])]
#[case::no_flag_lists_both("", "/v1/models", &["oracle-down", "oracle-up"])]
#[case::setting_hides_without_the_flag(PROXY_WIDE, "/models", &["oracle-up"])]
#[case::false_keeps_the_setting(PROXY_WIDE, "/v1/models?healthy_only=false", &["oracle-up"])]
#[case::allowed_fails_policy_hides_nothing(
    POLICY,
    "/v1/models?healthy_only=true",
    &["oracle-down", "oracle-up"]
)]
#[tokio::test]
async fn healthy_only_lists_the_groups_with_a_healthy_deployment(
    #[case] settings: &str,
    #[case] uri: &str,
    #[case] listed: &[&str],
) {
    let (status, body) = send_unhealthy(settings, uri).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), listed);
}

#[rstest]
#[case::hidden(
    "/v1/models/oracle-down?healthy_only=true",
    404,
    r#"{"detail":"The model `oracle-down` does not exist or is not accessible"}"#
)]
#[case::visible(
    "/models/oracle-up?healthy_only=true",
    200,
    r#"{"id":"oracle-up","object":"model","created":1677610602,"owned_by":"azure"}"#
)]
#[tokio::test]
async fn healthy_only_retrieve_answers_404_only_for_a_hidden_group(
    #[case] uri: &str,
    #[case] status: u16,
    #[case] body: &str,
) {
    assert_eq!(send_unhealthy("", uri).await, (status, body.to_owned()));
}

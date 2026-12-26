#![cfg(test)]
use super::model_routes;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::router;
use crate::routes::tests::{executor_and_shared, state_for};
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::cooldown_state::health::{HealthSnapshot, HealthState};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt as _;
const CONFIG: &str = "model_list:
  - {model_name: oracle-shared, litellm_params: {model: openai/oracle-first}}
  - {model_name: oracle-azure, litellm_params: {model: azure/oracle-azure}}
  - {model_name: oracle-shared, litellm_params: {model: azure/oracle-second}}
  - {model_name: oracle-bare, litellm_params: {model: gpt-4o-mini}}
";
const NAMES: [&str; 3] = ["oracle-shared", "oracle-azure", "oracle-bare"];
const WILDCARD: &str = "model_list: [{model_name: openai/*, litellm_params: {model: openai/*}}]";
const BOOL_ISSUE: &str = r#""msg":"not a boolean","type":"bool_parsing"}"#;

// the config's deployments behind the state's live router, each with the extra model_info of its model_list position
fn live_state(config: &str, model_info: Vec<JsonObject>) -> Arc<ServerState> {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let document = loader.load(config).unwrap();
    let state = state_for(&document);
    let mut parts = RouterParts::from_config(&document, false, RouterConstruction::default());
    for (entry, extra) in parts.entries.iter_mut().zip(model_info) {
        entry.model_info.extend(extra);
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

fn info(fields: &[(&str, Json)]) -> JsonObject {
    fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn key(fields: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

fn as_key(uri: &str, fields: &str) -> Request<Body> {
    Request::get(uri)
        .extension(key(fields))
        .body(Body::empty())
        .unwrap()
}

fn detail(message: &str) -> String {
    format!(r#"{{"detail":"{message}"}}"#)
}

async fn respond(app: &Router, request: Request<Body>) -> (u16, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

// the whole application over a live router, for a caller of a proxy with no master key
async fn send(config: &str, uri: &str, header: &str) -> (u16, String) {
    let app = router(live_state(config, Vec::new()), Router::new(), Router::new());
    let request = Request::get(uri).header(header, "2023-06-01");
    respond(&app, request.body(Body::empty()).unwrap()).await
}

#[derive(Deserialize)]
struct Listed {
    object: String,
    data: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    owned_by: String,
    #[serde(default)]
    metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    fallbacks: Vec<String>,
}

#[derive(Deserialize)]
struct AnthropicList {
    data: Vec<AnthropicRow>,
    has_more: bool,
}

#[derive(Deserialize)]
struct AnthropicRow {
    id: String,
    display_name: String,
    #[serde(default)]
    source_model: Option<String>,
}

fn ids(bytes: &[u8]) -> Vec<String> {
    let response: Listed = serde_json::from_slice(bytes).unwrap();
    assert_eq!(response.object, "list");
    response.data.into_iter().map(|row| row.id).collect()
}

fn row(body: &str) -> (String, String) {
    let found: Row = serde_json::from_str(body).unwrap();
    (found.id, found.owned_by)
}

#[rstest]
#[case::v1("/v1/models", &NAMES)]
#[case::bare("/models", &NAMES)]
#[case::expanded_scope("/models?scope=expand", &NAMES)]
#[case::flags_without_effect(
    "/v1/models?return_wildcard_routes=YES&include_model_access_groups=1&healthy_only=on&team_id=t",
    &NAMES
)]
#[case::last_repeated_value(
    "/v1/models?scope=x&scope=expand&include_metadata=1&include_metadata=f",
    &NAMES
)]
#[case::only_access_groups("/v1/models?only_model_access_groups=TRUE", &[])]
#[tokio::test]
async fn model_list_names_each_group_once_in_config_order(
    #[case] uri: &str,
    #[case] listed: &[&str],
) {
    let (status, body) = send(CONFIG, uri, "x-other").await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), listed);
}
#[rstest]
#[case::first_deployment(
    "/v1/models/oracle-shared",
    r#"{"id":"oracle-shared","object":"model","created":1677610602,"owned_by":"openai"}"#
)]
#[case::provider_prefix(
    "/models/oracle-azure?healthy_only=false",
    r#"{"id":"oracle-azure","object":"model","created":1677610602,"owned_by":"azure"}"#
)]
#[tokio::test]
async fn model_retrieve_owns_the_row_by_the_first_deployment(
    #[case] uri: &str,
    #[case] body: &str,
) {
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
#[case::bad_scope(
    "/v1/models?scope=nope",
    400,
    "Invalid scope parameter. Only 'expand' is currently supported. Received: nope"
)]
#[tokio::test]
async fn model_list_errors_match_litellm_status(
    #[case] uri: &str,
    #[case] status: u16,
    #[case] message: &str,
) {
    assert_eq!(
        send(CONFIG, uri, "x-other").await,
        (status, detail(message))
    );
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
    let app = model_routes().layer(Extension(live_state(GRANTS, Vec::new())));
    let (status, body) = respond(&app, request).await;
    assert_eq!(status, 200);
    ids(body.as_bytes())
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
    assert_eq!(as_caller(as_key(path, fields)).await, expected);
}

#[tokio::test]
async fn reads_projected_key_grants() {
    let mut context = master_caller();
    context.principal.source_key.0 = Some(key(r#"{"models":["protected"]}"#));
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
    let (status, body) = send(&config, "/v1/models", "x-other").await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), NAMES);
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

// oracle-shared keeps one unblocked deployment, and both of oracle-paused's are paused
const PAUSED: &str = "model_list:
  - {model_name: oracle-shared, litellm_params: {model: openai/oracle-first}}
  - {model_name: oracle-paused, litellm_params: {model: azure/oracle-paused}}
  - {model_name: oracle-shared, litellm_params: {model: azure/oracle-second}}
  - {model_name: oracle-paused, litellm_params: {model: azure/oracle-spare}}
";

#[tokio::test]
async fn full_listing_hides_a_model_whose_every_deployment_is_blocked() {
    let blocked = info(&[("blocked", Json::Bool(true))]);
    let deployments = vec![blocked.clone(), blocked.clone(), JsonObject::new(), blocked];
    let app = router(
        live_state(PAUSED, deployments),
        Router::new(),
        Router::new(),
    );
    let (status, body) = respond(&app, get("/v1/models")).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["oracle-shared"]);
    let message = "The model `oracle-paused` does not exist or is not accessible";
    let retrieved = respond(&app, get("/v1/models/oracle-paused")).await;
    assert_eq!(retrieved, (404, detail(message)));
    let (kept, kept_body) = respond(&app, get("/v1/models/oracle-shared")).await;
    assert_eq!(kept, 200);
    assert_eq!(
        row(&kept_body),
        ("oracle-shared".to_owned(), "openai".to_owned())
    );
}

#[tokio::test]
async fn full_listing_scope_expand_lists_every_model_for_the_master_key() {
    let config = format!("{CONFIG}general_settings: {{master_key: sk-oracle}}\n");
    let app = router(
        live_state(&config, Vec::new()),
        Router::new(),
        Router::new(),
    );
    let request = Request::get("/v1/models?scope=expand")
        .header("authorization", "Bearer sk-oracle")
        .body(Body::empty())
        .unwrap();
    let (status, body) = respond(&app, request).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), NAMES);
}

#[tokio::test]
async fn full_listing_scope_expand_keeps_an_internal_users_own_models() {
    let app = model_routes().layer(Extension(live_state(CONFIG, Vec::new())));
    let caller = r#"{"user_role":"internal_user","user_id":"user-1","models":["oracle-azure"]}"#;
    let (status, body) = respond(&app, as_key("/v1/models?scope=expand", caller)).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["oracle-azure"]);
}

const FALLBACKS: &str = "model_list:
  - {model_name: oracle-chat, litellm_params: {model: openai/oracle-chat}}
  - {model_name: oracle-azure, litellm_params: {model: azure/oracle-azure}}
router_settings: {fallbacks: [{oracle-chat: [oracle-azure]}]}
";

#[tokio::test]
async fn full_listing_include_metadata_lists_each_rows_fallbacks() {
    let app = router(
        live_state(FALLBACKS, Vec::new()),
        Router::new(),
        Router::new(),
    );
    let (status, body) = respond(&app, get("/v1/models?include_metadata=true")).await;
    assert_eq!(status, 200);
    let listed: Listed = serde_json::from_str(&body).unwrap();
    let fallbacks: Vec<(String, Vec<String>)> = listed
        .data
        .into_iter()
        .map(|found| (found.id, found.metadata.unwrap().fallbacks))
        .collect();
    let expected = [
        ("oracle-chat".to_owned(), vec!["oracle-azure".to_owned()]),
        ("oracle-azure".to_owned(), Vec::new()),
    ];
    assert_eq!(fallbacks, expected);
    let bogus = respond(
        &app,
        get("/v1/models?include_metadata=true&fallback_type=bogus"),
    )
    .await;
    let message =
        "Invalid fallback_type. Must be one of: ['general', 'context_window', 'content_policy']";
    assert_eq!(bogus, (400, detail(message)));
}

#[tokio::test]
async fn full_listing_anthropic_version_names_rows_by_their_display_name() {
    let display = info(&[("display_name", text("Oracle Azure"))]);
    let app = router(
        live_state(CONFIG, vec![JsonObject::new(), display]),
        Router::new(),
        Router::new(),
    );
    let request = Request::get("/v1/models")
        .header("anthropic-version", "2023-06-01")
        .body(Body::empty())
        .unwrap();
    let (status, body) = respond(&app, request).await;
    assert_eq!(status, 200);
    let listed: AnthropicList = serde_json::from_str(&body).unwrap();
    let names: Vec<(&str, &str)> = listed
        .data
        .iter()
        .map(|found| (found.id.as_str(), found.display_name.as_str()))
        .collect();
    let expected = [
        ("oracle-shared", "oracle-shared"),
        ("oracle-azure", "Oracle Azure"),
        ("oracle-bare", "oracle-bare"),
    ];
    assert_eq!(names, expected);
    assert!(!listed.has_more);
}

#[tokio::test]
async fn full_listing_claude_code_lists_gpt_4o_under_its_router_id() {
    let config = "model_list:\n  - {model_name: gpt-4o, litellm_params: {model: openai/gpt-4o}}\n";
    let app = router(live_state(config, Vec::new()), Router::new(), Router::new());
    let request = Request::get("/v1/models")
        .header("anthropic-version", "2023-06-01")
        .header("user-agent", "claude-cli/2.0.0 (external, cli)")
        .body(Body::empty())
        .unwrap();
    let (status, body) = respond(&app, request).await;
    assert_eq!(status, 200);
    let listed: AnthropicList = serde_json::from_str(&body).unwrap();
    let views: Vec<(&str, Option<&str>)> = listed
        .data
        .iter()
        .map(|found| (found.id.as_str(), found.source_model.as_deref()))
        .collect();
    assert_eq!(views, [("claude-router-6770742d346f", Some("gpt-4o"))]);
}

const TEAM: &str = "model_list:
  - {model_name: model_name_t1_abc, litellm_params: {model: azure/oracle-team}}
  - {model_name: oracle-azure, litellm_params: {model: azure/oracle-azure}}
";

#[tokio::test]
async fn full_listing_team_row_lists_and_retrieves_under_its_public_name() {
    let team = info(&[
        ("team_id", text("t1")),
        ("team_public_model_name", text("gpt-team")),
    ]);
    let app = model_routes().layer(Extension(live_state(TEAM, vec![team])));
    let caller = r#"{"team_id":"t1","models":["model_name_t1_abc"]}"#;
    let (status, body) = respond(&app, as_key("/v1/models", caller)).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["gpt-team"]);
    let (found, found_body) = respond(&app, as_key("/v1/models/gpt-team", caller)).await;
    assert_eq!(found, 200);
    assert_eq!(
        row(&found_body),
        ("gpt-team".to_owned(), "azure".to_owned())
    );
}

#[tokio::test]
async fn full_listing_key_alias_lists_a_row_and_retrieves_its_target() {
    let app = model_routes().layer(Extension(live_state(CONFIG, Vec::new())));
    let caller = r#"{"models":["oracle-azure"],"aliases":{"my-azure":"oracle-azure"}}"#;
    let (status, body) = respond(&app, as_key("/v1/models", caller)).await;
    assert_eq!(status, 200);
    assert_eq!(ids(body.as_bytes()), ["oracle-azure", "my-azure"]);
    let (found, found_body) = respond(&app, as_key("/v1/models/my-azure", caller)).await;
    assert_eq!(found, 200);
    assert_eq!(
        row(&found_body),
        ("my-azure".to_owned(), "azure".to_owned())
    );
}

#[tokio::test]
async fn full_listing_bare_model_retrieves_with_the_inferred_provider() {
    let (status, body) = send(CONFIG, "/v1/models/oracle-bare", "x-other").await;
    assert_eq!(status, 200);
    assert_eq!(row(&body), ("oracle-bare".to_owned(), "openai".to_owned()));
}

// the CONFIG router behind a proxy started with litellm --model; the loaded Config drops here, not across the listing's awaits
fn cli_state(user_model: &str) -> Arc<ServerState> {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let document = loader.load(CONFIG).unwrap();
    let (executor, mut shared) = executor_and_shared(&document);
    shared.cli.user_model = Some(user_model.to_owned());
    let state = Arc::new(ServerState::new(
        &document,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let installed =
        state
            .shared
            .router
            .install_from_config(&document, false, RouterConstruction::default());
    assert!(installed.unwrap());
    state
}

// get_complete_model_list appends the CLI model after the proxy's models when the caller's key and team name none
#[tokio::test]
async fn full_listing_lists_the_cli_model_after_the_router_models() {
    let app = router(cli_state("cli-model"), Router::new(), Router::new());
    let (status, body) = respond(&app, get("/v1/models")).await;
    assert_eq!(status, 200);
    let expected = ["oracle-shared", "oracle-azure", "oracle-bare", "cli-model"];
    assert_eq!(ids(body.as_bytes()), expected);
}

#[tokio::test]
async fn retrieve_without_a_router_answers_router_not_initialized() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let state = state_for(&loader.load(CONFIG).unwrap());
    let app = model_routes().layer(Extension(state));
    let caller = r#"{"models":["oracle-azure"]}"#;
    let answer = respond(&app, as_key("/v1/models/oracle-azure", caller)).await;
    assert_eq!(answer, (500, detail("Router not initialized")));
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
        let built = state_for(&config);
        let installed =
            built
                .shared
                .router
                .install_from_config(&config, false, RouterConstruction::default());
        assert!(installed.unwrap());
        built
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
    respond(&router(state, Router::new(), Router::new()), get(uri)).await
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

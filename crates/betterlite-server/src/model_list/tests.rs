#![cfg(test)]
use super::model_routes;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::routing::routing_value_store::wall_clock;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::cooldown_state::health::{HealthSnapshot, HealthState};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use serde::Deserialize;
use std::collections::BTreeMap;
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
    r#"{"id":"oracle-bare","object":"model","created":1677610602,"owned_by":"openai"}],"object":"list"}"#
);
const BOOL_ISSUE: &str = r#""msg":"not a boolean","type":"bool_parsing"}"#;
async fn send(config: &str, uri: &str, header: &str) -> (u16, String) {
    // a loaded Config is large, so it drops here instead of sitting in this future across the await
    let call = {
        let loader = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        };
        let document = loader.load(config).unwrap();
        let application = router(state_for(&document), Router::new(), Router::new());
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
#[tokio::test]
async fn model_list_names_each_group_once_in_config_order(#[case] uri: &str, #[case] body: &str) {
    assert_eq!(send(CONFIG, uri, "x-other").await, (200, body.to_owned()));
}
#[rstest]
#[case::unknown_model("/v1/models/missing", 404, "model missing is not configured")]
#[case::comma_list("/models/a,b", 404, "model a,b is not configured")]
#[case::bad_scope("/v1/models?scope=nope", 400, "scope must be expand, got nope")]
#[case::metadata(
    "/v1/models?include_metadata=true",
    501,
    "betterlite does not support include_metadata yet"
)]
#[case::bare_model_provider(
    "/v1/models/oracle-bare",
    501,
    "betterlite does not support the model gpt-4o-mini without a provider prefix yet"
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
async fn refuses_anthropic_format() {
    let body = r#"{"detail":"betterlite does not support the Anthropic model list yet"}"#;
    assert_eq!(
        send(CONFIG, "/v1/models", "anthropic-version").await,
        (501, body.to_owned())
    );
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
        let app = model_routes(&config.model_list).layer(Extension(state_for(&config)));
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

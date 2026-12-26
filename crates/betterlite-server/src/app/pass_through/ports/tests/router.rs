use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::passthrough_selection::error::PassthroughSelectionError;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_ops::endpoints::passthrough_config_writes::settings_port::GeneralSettingsStore as _;
use betterlite_server_passthrough::passthrough_openai_routes::socket::ModelAllowlistPort as _;
use betterlite_server_passthrough::vertex_passthrough_auth::router_model::VertexDeploymentLookup as _;
use rand::rngs::SysError;
use rstest::rstest;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::super::PassThroughPorts;
use super::super::router::{AllowlistAdapter, PassthroughLookup};
use super::vertex::port_inputs;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

fn texts(values: &[&str]) -> JsonData {
    JsonData::Array(
        values
            .iter()
            .map(|value| JsonData::String((*value).to_owned()))
            .collect(),
    )
}

fn key(models: &[&str], team_models: &[&str], team_id: Option<&str>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::from([
        ("models".to_owned(), texts(models)),
        ("team_models".to_owned(), texts(team_models)),
    ]);
    if let Some(team) = team_id {
        fields.insert("team_id".to_owned(), JsonData::String(team.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[rstest]
#[case::key_and_team_lists(&["gpt-4o"], &["claude-3"], None, vec![vec!["gpt-4o"], vec!["claude-3"]])]
#[case::all_team_models_without_a_team(&["all-team-models"], &["claude-3"], None, vec![vec![], vec!["claude-3"]])]
#[case::all_team_models_with_a_team(&["all-team-models"], &["claude-3"], Some("team-1"), vec![vec!["claude-3"], vec!["claude-3"]])]
#[tokio::test]
async fn router_allowlists_without_a_database_are_the_key_and_team_lists(
    #[case] models: &[&str],
    #[case] team_models: &[&str],
    #[case] team_id: Option<&str>,
    #[case] expected: Vec<Vec<&str>>,
) {
    let state = state_for(&empty_config());
    assert!(!state.model_grant_intersection.database);
    let adapter = AllowlistAdapter {
        state,
        tasks: TaskTracker::new(),
    };

    let allowlists = adapter
        .model_allowlists(&key(models, team_models, team_id))
        .await
        .unwrap();

    assert_eq!(allowlists, expected);
}

const DEPLOYMENTS: &str = "
model_list:
  - model_name: vision
    litellm_params:
      model: vertex_ai/gemini-1.5-pro
    model_info:
      id: ordinary
  - model_name: vision
    litellm_params:
      model: vertex_ai/gemini-1.5-flash
    model_info:
      id: enabled
      access_groups: [operators]
router_settings:
  model_group_alias:
    camera: vision
  routing_groups:
    - group_name: media
      models: [vision]
      routing_strategy: simple-shuffle
";

fn vertex_parts(settings: &str) -> RouterParts {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(settings)
    .unwrap();
    // RouterParts carries the raw model_list keys the typed config projection leaves out.
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let enabled = parts.entries.last_mut().unwrap();
    enabled
        .litellm_params
        .insert("use_in_pass_through".to_owned(), Json::Bool(true));
    enabled.litellm_params.insert(
        "vertex_project".to_owned(),
        Json::Text("project-a".to_owned()),
    );
    enabled.litellm_params.insert(
        "vertex_location".to_owned(),
        Json::Text("us-east4".to_owned()),
    );
    parts
}

#[tokio::test]
async fn ports_share_settings_credentials_and_logging() {
    let state = state_for(&empty_config());
    let ports = PassThroughPorts::new(&state, port_inputs());
    assert!(Arc::ptr_eq(&ports.settings, &state.shared.general_settings));
    assert!(Arc::ptr_eq(
        &ports.credentials.router,
        &state.shared.config_sync.pass_through.credentials
    ));
    assert!(Arc::ptr_eq(
        &ports.hooks.logging,
        &state.shared.proxy_logging
    ));
    assert!(Arc::ptr_eq(
        &ports.vector_registry.vector_stores,
        &state.shared.vector_stores
    ));
    assert!(Arc::ptr_eq(&ports.key_auth.state, &state));
    assert!(Arc::ptr_eq(&ports.allowlists.state, &state));
    let error = ports
        .settings
        .get_field("pass_through_endpoints")
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn lookup_reads_a_late_router_and_returns_the_selected_row() {
    let state = state_for(&empty_config());
    let ports = PassThroughPorts::new(&state, port_inputs());
    let lookup = &ports.deployment_lookup;
    assert!(
        lookup
            .deployment_for_pass_through("camera")
            .unwrap()
            .is_none()
    );
    let router = ProxyRouter::build(vertex_parts(DEPLOYMENTS)).unwrap();
    let catalog = router.catalog_snapshot();
    let expected = router
        .catalog_queries(&catalog)
        .lookup
        .get_deployment("enabled")
        .unwrap()
        .unwrap()
        .clone();
    assert!(state.shared.router.install(router));
    let found = lookup
        .deployment_for_pass_through("camera")
        .unwrap()
        .unwrap();
    assert_eq!(found.litellm_params, expected.litellm_params);
    assert_eq!(found.model_info, Some(Json::Object(expected.model_info)));
    assert_eq!(
        found.litellm_params.get("vertex_project"),
        Some(&Json::Text("project-a".to_owned()))
    );
}

#[tokio::test]
async fn lookup_keeps_the_selection_error_for_a_disabled_id() {
    let state = state_for(&empty_config());
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(vertex_parts(DEPLOYMENTS)).unwrap())
    );
    let ports = PassThroughPorts::new(&state, port_inputs());
    let Err(error) = ports
        .deployment_lookup
        .deployment_for_pass_through("ordinary")
    else {
        panic!("a deployment without pass-through enabled must be refused");
    };
    let expected = PassthroughSelectionError::DeploymentNotConfigured {
        deployment_id: "ordinary".to_owned(),
    };
    assert_eq!(error.to_string(), expected.to_string());
}

#[rstest]
#[case::by_group("media", DEPLOYMENTS)]
#[case::by_fallback("unknown", &format!("{DEPLOYMENTS}  fallbacks:\n    - '*': [vision]\n"))]
#[case::by_provider("gpt-4o", &DEPLOYMENTS.replace("model_name: vision", "model_name: 'openai/*'"))]
#[case::by_selector("media", &DEPLOYMENTS.replace("simple-shuffle", "least-busy"))]
#[case::usage("media", &DEPLOYMENTS.replace("simple-shuffle", "usage-based-routing"))]
#[case::usage_v2("media", &DEPLOYMENTS.replace("simple-shuffle", "usage-based-routing-v2"))]
#[case::latency("media", &DEPLOYMENTS.replace("simple-shuffle", "latency-based-routing"))]
#[case::cost("media", &DEPLOYMENTS.replace("simple-shuffle", "cost-based-routing"))]
#[tokio::test]
async fn lookup_uses_the_router_catalog_and_strategy(#[case] model: &str, #[case] settings: &str) {
    let state = state_for(&empty_config());
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(vertex_parts(settings)).unwrap())
    );
    let ports = PassThroughPorts::new(&state, port_inputs());
    let found = ports
        .deployment_lookup
        .deployment_for_pass_through(model)
        .unwrap()
        .unwrap();
    let Some(Json::Object(info)) = found.model_info else {
        panic!("the selected deployment carries model_info");
    };
    assert_eq!(info.get("id"), Some(&Json::Text("enabled".to_owned())));
    assert_eq!(
        info.get("access_groups"),
        Some(&Json::List(vec![Json::Text("operators".to_owned())]))
    );
}

fn install_least_busy(state: &ServerState, catalog: &str) {
    let mut parts = vertex_parts(&catalog.replace("simple-shuffle", "least-busy"));
    let first = parts.entries.first_mut().unwrap();
    first
        .litellm_params
        .insert("use_in_pass_through".to_owned(), Json::Bool(true));
    first
        .litellm_params
        .insert("weight".to_owned(), Json::Number(Number::from(1_u64)));
    let router = ProxyRouter::build(parts).unwrap();
    assert!(state.shared.router.install(router));
}

#[rstest]
#[case::group("media", "media", DEPLOYMENTS, "")]
#[case::member("vision", "vision", DEPLOYMENTS, "")]
#[case::group_alias("camera", "vision", DEPLOYMENTS, "")]
#[case::global_alias(
    "camera",
    "translated",
    DEPLOYMENTS,
    "litellm_settings:\n  model_alias_map: {vision: translated}\n"
)]
#[case::fallback(
    "unknown",
    "vision",
    &format!("{}  fallbacks:\n    - '*': [vision]\n", DEPLOYMENTS.replace("[vision]", "[unknown]")),
    ""
)]
#[case::wildcard(
    "gpt-4o",
    "gpt-4o",
    &DEPLOYMENTS.replace("model_name: vision", "model_name: 'openai/*'").replace("[vision]", "[gpt-4o]"),
    ""
)]
#[case::provider_model(
    "vertex_ai/gemini-1.5-pro",
    "vertex_ai/gemini-1.5-pro",
    &DEPLOYMENTS.replace("gemini-1.5-flash", "gemini-1.5-pro").replace("[vision]", "[vertex_ai/gemini-1.5-pro]"),
    ""
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn least_busy_counts_use_the_resolved_catalog_group(
    #[case] model: &str,
    #[case] resolved: &str,
    #[case] catalog: &str,
    #[case] settings: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(settings)
    .unwrap();
    let state = state_for(&config);
    install_least_busy(&state, catalog);
    let counters = state.routing.least_busy().unwrap();
    let busy = request_count_key(resolved, "ordinary").unwrap();
    assert!(counters.add_local(&busy, 1).is_none());
    // Counts under other names point to the opposite deployment.
    for other in [model, "vision", "media", "openai/*"] {
        if other != resolved {
            let competing = request_count_key(other, "enabled").unwrap();
            assert!(counters.add_local(&competing, 1).is_none());
        }
    }
    let ports = PassThroughPorts::new(&state, port_inputs());
    let selected = ports
        .deployment_lookup
        .deployment_for_pass_through(model)
        .unwrap()
        .unwrap();
    let Some(Json::Object(info)) = selected.model_info else {
        panic!("the selected deployment carries model_info");
    };
    assert_eq!(info.get("id"), Some(&Json::Text("enabled".to_owned())));
}

#[tokio::test]
async fn lookup_reports_random_source_failure_without_selecting() {
    let state = state_for(&empty_config());
    let router = ProxyRouter::build(vertex_parts(DEPLOYMENTS)).unwrap();
    assert!(state.shared.router.install(router));
    let lookup = PassthroughLookup {
        state,
        random: || Err(SysError::UNSUPPORTED),
    };
    let Err(error) = lookup.deployment_for_pass_through("vision") else {
        panic!("no deployment can be selected without a random source");
    };
    assert_eq!(
        error.to_string(),
        "no pass-through deployment is available for model vision"
    );
}

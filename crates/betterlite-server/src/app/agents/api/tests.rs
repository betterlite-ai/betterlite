#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::identity::FailureCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::management_rbac::guard::AdminPrivileges as _;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupStore as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentListSettings as _;
use betterlite_server_mcp::agent_endpoints::agent_writes::AgentWriteStore as _;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads as _;
use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders as _;
use betterlite_server_mcp::agent_persistence::error::AgentPersistenceError;
use rstest::rstest;
use tower::ServiceExt as _;

use super::admin::admin_state;
use super::embedder::InferenceAgentEmbedders;
use super::public_groups::{PublicAgentGroups, ServerAgentListSettings};
use super::routes;
use super::settings::{identity_settings, jwt_agent_settings};
use super::stores::{StoreIdentityStatus, privileges, write_store};
use crate::app::agents::services::AgentServices;
use crate::app::inference::router_calls::embedder::router_embedder;
use crate::proxy_logging::ports::ProxyHooks;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const JWT_CONFIG: &str = "general_settings:\n  enable_jwt_auth: true\n  litellm_jwtauth:\n    agent_id_jwt_field: agent\n    issuers:\n      - issuer: https://login.example/tenant/v2.0\n        audience: api://agents\n      - issuer: https://other.example\n        disable_audience_validation: true\n";
const FIELD_ONLY: &str = "general_settings:\n  litellm_jwtauth:\n    agent_id_jwt_field: agent\n";
const SWITCH_ONLY: &str = "general_settings:\n  enable_jwt_auth: true\n";
const GROUPS_CONFIG: &str =
    "litellm_settings:\n  public_agent_groups: [research]\n  agent_search_embedding_model: embed\n";
const EMBED_CONFIG: &str = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  num_retries: 0\n";

fn config(source: &str, environment: &[(&str, &str)]) -> Config {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }.load(source).unwrap()
}

fn names(groups: &[&str]) -> Vec<String> {
    groups.iter().map(|group| (*group).to_owned()).collect()
}

fn embedders(state: &Arc<ServerState>) -> InferenceAgentEmbedders {
    InferenceAgentEmbedders {
        router: Arc::clone(&state.shared.router),
        embedder: router_embedder(state).unwrap(),
    }
}

#[test]
fn identity_settings_read_the_jwt_sections_and_the_four_variables() {
    let loaded = config(
        JWT_CONFIG,
        &[
            ("JWT_ISSUER", "https://issuer.example"),
            ("JWT_AUDIENCE", "api://gateway"),
            ("MICROSOFT_TENANT", "tenant-1"),
            ("MICROSOFT_CLIENT_ID", "client-1"),
        ],
    );
    let settings = identity_settings(&loaded);
    assert!(settings.enable_jwt_auth);
    let issuers: Vec<&str> = settings
        .issuers
        .iter()
        .map(|entry| entry.issuer.as_str())
        .collect();
    assert_eq!(
        issuers,
        ["https://login.example/tenant/v2.0", "https://other.example"]
    );
    assert_eq!(
        settings.jwt_issuer.as_deref(),
        Some("https://issuer.example")
    );
    assert_eq!(settings.jwt_audience.as_deref(), Some("api://gateway"));
    assert_eq!(settings.microsoft_tenant.as_deref(), Some("tenant-1"));
    assert_eq!(settings.microsoft_client_id.as_deref(), Some("client-1"));
}

#[test]
fn identity_settings_default_to_off_with_nothing_set() {
    let settings = identity_settings(&config("", &[]));
    assert!(!settings.enable_jwt_auth);
    assert!(settings.issuers.is_empty());
    assert_eq!(settings.jwt_issuer, None);
    assert_eq!(settings.jwt_audience, None);
    assert_eq!(settings.microsoft_tenant, None);
    assert_eq!(settings.microsoft_client_id, None);
}

#[test]
fn identity_settings_keep_empty_variables_as_given() {
    let loaded = config(
        "",
        &[
            ("JWT_ISSUER", ""),
            ("JWT_AUDIENCE", ""),
            ("MICROSOFT_TENANT", ""),
            ("MICROSOFT_CLIENT_ID", ""),
        ],
    );
    let settings = identity_settings(&loaded);
    assert_eq!(settings.jwt_issuer.as_deref(), Some(""));
    assert_eq!(settings.jwt_audience.as_deref(), Some(""));
    assert_eq!(settings.microsoft_tenant.as_deref(), Some(""));
    assert_eq!(settings.microsoft_client_id.as_deref(), Some(""));
}

#[test]
fn identity_settings_keep_issuers_while_the_switch_is_off() {
    let loaded = config(
        "general_settings:\n  litellm_jwtauth:\n    issuers:\n      - issuer: https://login.example\n        audience: api://agents\n",
        &[],
    );
    let settings = identity_settings(&loaded);
    assert!(!settings.enable_jwt_auth);
    assert_eq!(settings.issuers.len(), 1);
}

#[rstest]
#[case::nothing_set("", [false, false])]
#[case::switch_only(SWITCH_ONLY, [true, false])]
#[case::field_only(FIELD_ONLY, [false, true])]
#[case::both(JWT_CONFIG, [true, true])]
fn jwt_agent_settings_read_the_switch_and_the_agent_field(
    #[case] source: &str,
    #[case] expected: [bool; 2],
) {
    let settings = jwt_agent_settings(&config(source, &[]));
    assert_eq!([settings.enabled, settings.agent_id_field_set], expected);
}

#[test]
fn a_make_public_write_is_seen_by_the_next_list_read() {
    let loaded = config(GROUPS_CONFIG, &[]);
    let groups = PublicAgentGroups::new(&loaded);
    let list = ServerAgentListSettings {
        groups: groups.clone(),
        jwt: jwt_agent_settings(&loaded),
        search: loaded.sections.agent_search.clone(),
    };
    assert_eq!(list.public_agent_groups(), Some(names(&["research"])));
    groups.set_groups(vec![String::from("research"), String::from("agent-2")]);
    assert_eq!(
        list.public_agent_groups(),
        Some(names(&["research", "agent-2"]))
    );
    assert_eq!(groups.groups(), Some(names(&["research", "agent-2"])));
}

#[test]
fn the_holder_starts_unset_without_configured_groups() {
    let groups = PublicAgentGroups::new(&config("", &[]));
    assert_eq!(groups.groups(), None);
    groups.set_groups(Vec::new());
    assert_eq!(groups.groups(), Some(Vec::new()));
}

#[test]
fn the_list_settings_answer_the_values_read_at_mount() {
    let loaded = config(&format!("{GROUPS_CONFIG}{JWT_CONFIG}"), &[]);
    let list = ServerAgentListSettings {
        groups: PublicAgentGroups::new(&loaded),
        jwt: jwt_agent_settings(&loaded),
        search: loaded.sections.agent_search.clone(),
    };
    let jwt = list.jwt_agent_settings();
    assert!(jwt.enabled);
    assert!(jwt.agent_id_field_set);
    assert_eq!(
        list.search_settings().embedding_model.as_deref(),
        Some("embed")
    );
}

#[test]
fn without_a_router_there_is_no_embedder() {
    let state = state_for(&config(EMBED_CONFIG, &[]));
    assert!(state.shared.router.get().is_none());
    let found = embedders(&state).embedder_for("embed", &master_caller());
    assert!(found.is_none());
}

#[tokio::test]
async fn with_a_router_the_embedder_runs_the_router_embedder() {
    let state = state_for(&config(EMBED_CONFIG, &[]));
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let hooks = Arc::new(RecordingProxyHooks::default());
    let shared_hooks = Arc::clone(&hooks);
    let recorded: Arc<dyn ProxyHooks> = shared_hooks;
    install_hooks_service(&state.shared.proxy_logging, recorded);
    let embedder = embedders(&state)
        .embedder_for("embed", &master_caller())
        .unwrap();
    let texts = [String::from("find a research agent")];
    // the router has no aembedding executor yet, so the pre-call hook is what shows the call reached router_embedder
    embedder.embed(&texts).await.unwrap_err();
    assert_eq!(hooks.calls().pre_calls, 1);
}

const CREATE_BODY: &str = r#"{"agent_name":"writer"}"#;
const PRISMA_TEXT: &str = r#"{"detail":"Prisma client not initialized"}"#;
const POLICY_TEXT: &str = r#"{"detail":"Agent policy could not be loaded"}"#;
const NO_DB_TEXT: &str = r#"{"detail":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}"#;
const MISSING_TEXT: &str = r#"{"detail":"Agent with ID agent-1 not found"}"#;

fn services(state: &ServerState) -> AgentServices {
    AgentServices::new(&state.config, &state.shared)
}

#[tokio::test]
async fn the_status_read_without_a_database_is_policy_unavailable() {
    let status = StoreIdentityStatus { store: None };
    let failure = status.agent("agent-1").await.unwrap_err();
    assert_eq!(failure.code, FailureCode::PolicyUnavailable);
    assert_eq!(failure.message, "Agent policy could not be loaded");
}

#[tokio::test]
async fn the_write_store_without_a_database_answers_no_connection() {
    let state = state_for(&config("", &[]));
    let failure = write_store(&state.shared)
        .delete_agent("agent-1")
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        AgentPersistenceError::Database(DbError::NoDbConnected)
    ));
}

#[test]
fn without_a_database_the_privileges_read_users_but_no_teams() {
    let state = state_for(&config("", &[]));
    let built = privileges(&state, &services(&state));
    assert!(built.users.is_some());
    assert!(built.teams.is_none());
}

#[rstest]
#[case::proxy_admin_with_users(true, true, true)]
#[case::member_with_users(true, false, false)]
#[case::proxy_admin_without_users(false, true, true)]
#[case::member_without_users(false, false, false)]
#[tokio::test]
async fn without_team_reads_only_a_proxy_admin_has_admin_privileges(
    #[case] with_users: bool,
    #[case] proxy_admin: bool,
    #[case] expected: bool,
) {
    let state = state_for(&config("", &[]));
    let mut built = privileges(&state, &services(&state));
    if !with_users {
        built.users = None;
    }
    let caller = AdminCaller {
        user_id: Some("member"),
        proxy_admin,
    };
    assert_eq!(built.has_admin_privileges(&caller).await.unwrap(), expected);
}

#[rstest]
#[case::providers(Method::GET, "/v1/agents/identity/providers", "", StatusCode::OK, "[]")]
#[case::status(
    Method::GET,
    "/v1/agents/agent-1/identity",
    "",
    StatusCode::SERVICE_UNAVAILABLE,
    POLICY_TEXT
)]
#[case::create(
    Method::POST,
    "/v1/agents",
    CREATE_BODY,
    StatusCode::INTERNAL_SERVER_ERROR,
    PRISMA_TEXT
)]
#[case::delete(
    Method::DELETE,
    "/v1/agents/agent-1",
    "",
    StatusCode::INTERNAL_SERVER_ERROR,
    PRISMA_TEXT
)]
#[case::make_public(
    Method::POST,
    "/v1/agents/agent-1/make_public",
    "",
    StatusCode::INTERNAL_SERVER_ERROR,
    NO_DB_TEXT
)]
#[case::make_public_bulk(
    Method::POST,
    "/v1/agents/make_public",
    r#"{"agent_ids":["agent-1"]}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    NO_DB_TEXT
)]
#[case::kill_switch(
    Method::POST,
    "/v1/agents/agent-1/kill_switch",
    "",
    StatusCode::NOT_FOUND,
    MISSING_TEXT
)]
#[tokio::test]
async fn the_mounted_routes_answer_without_a_database(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &str,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let state = state_for(&config("", &[]));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .extension(master_caller())
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = routes(&state, &services(&state))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let answer: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer, serde_json::from_str::<JsonValue>(expected).unwrap());
}

#[tokio::test]
async fn the_admin_state_shares_the_holder_and_has_no_table_without_a_database() {
    let state = state_for(&config(GROUPS_CONFIG, &[]));
    let groups = PublicAgentGroups::new(&state.config);
    let admin = admin_state(&state, &services(&state), &groups);
    assert!(admin.database.is_none());
    admin
        .public_groups
        .set_groups(names(&["research", "agent-2"]));
    assert_eq!(groups.groups(), Some(names(&["research", "agent-2"])));
    assert_eq!(
        admin.litellm_proxy_admin_name.as_deref(),
        Some("default_user_id")
    );
}

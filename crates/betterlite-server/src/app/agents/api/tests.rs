#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_semantic::Embedder as _;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupStore as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentListSettings as _;
use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders as _;
use rstest::rstest;

use super::embedder::InferenceAgentEmbedders;
use super::public_groups::{PublicAgentGroups, ServerAgentListSettings};
use super::settings::{identity_settings, jwt_agent_settings};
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

fn seeded(loaded: &Config) -> PublicAgentGroups {
    PublicAgentGroups {
        current: Arc::new(RwLock::new(
            loaded.sections.agent_routes.public_agent_groups.clone(),
        )),
    }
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
#[case::nothing_set("", false, false)]
#[case::switch_only(SWITCH_ONLY, true, false)]
#[case::field_only(FIELD_ONLY, false, true)]
#[case::both(JWT_CONFIG, true, true)]
fn jwt_agent_settings_read_the_switch_and_the_agent_field(
    #[case] source: &str,
    #[case] enabled: bool,
    #[case] field_set: bool,
) {
    let settings = jwt_agent_settings(&config(source, &[]));
    assert_eq!(settings.enabled, enabled);
    assert_eq!(settings.agent_id_field_set, field_set);
}

#[test]
fn a_make_public_write_is_seen_by_the_next_list_read() {
    let loaded = config(GROUPS_CONFIG, &[]);
    let groups = seeded(&loaded);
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
    let groups = seeded(&config("", &[]));
    assert_eq!(groups.groups(), None);
    groups.set_groups(Vec::new());
    assert_eq!(groups.groups(), Some(Vec::new()));
}

#[test]
fn the_list_settings_answer_the_values_read_at_mount() {
    let loaded = config(&format!("{GROUPS_CONFIG}{JWT_CONFIG}"), &[]);
    let list = ServerAgentListSettings {
        groups: seeded(&loaded),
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
    // the deployment's api_base refuses connections, so only the pre-call hook shows the call reached router_embedder
    embedder.embed(&texts).await.unwrap_err();
    assert_eq!(hooks.calls().pre_calls, 1);
}

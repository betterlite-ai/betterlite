#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_server_ops::server_registries::vectors::VectorStores;

use super::BootRegistries;
use crate::config_boot::error::ConfigBootError;
use crate::config_boot::non_llm::load_non_llm_configs;
use crate::config_boot::test_support::config_from_yaml;

fn registries() -> (Arc<AgentRegistry>, BootRegistries) {
    let registry = Arc::new(AgentRegistry::default());
    let ports = BootRegistries::new(Arc::clone(&registry), Arc::default());
    (registry, ports)
}

fn vector_registries() -> (Arc<VectorStores>, BootRegistries) {
    let vectors = Arc::new(VectorStores::default());
    let ports = BootRegistries::new(Arc::new(AgentRegistry::default()), Arc::clone(&vectors));
    (vectors, ports)
}

fn store_ids(vectors: &VectorStores) -> Option<Vec<String>> {
    let stores = vectors.stores.read().unwrap();
    stores.as_ref().map(|registry| {
        registry
            .stores
            .iter()
            .filter_map(|store| store.vector_store_id.clone())
            .collect()
    })
}

fn names(registry: &AgentRegistry) -> Vec<String> {
    registry
        .get_agent_list(None)
        .into_iter()
        .map(|agent| agent.agent_name)
        .collect()
}

fn step_of(error: ConfigBootError) -> (&'static str, String) {
    let text = error.to_string();
    let ConfigBootError::Step { step, source } = error else {
        panic!("expected a config boot step, got {text}");
    };
    (step, source.to_string())
}

const TWO_AGENTS: &str = "agents:\n  - agent_name: alpha\n    agent_card_params:\n      model: gpt-4o\n  - agent_name: beta\n    agent_card_params:\n      model: claude-sonnet-5-5\n";

#[tokio::test]
async fn boot_agents_registers_every_config_agent() {
    let config = config_from_yaml(TWO_AGENTS);
    let (registry, ports) = registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    assert_eq!(
        names(&registry),
        vec![String::from("alpha"), String::from("beta")]
    );
    assert!(registry.get_agent_by_name("beta").is_some());
}

#[tokio::test]
async fn boot_agents_keeps_every_entry_field_type() {
    let config = config_from_yaml(
        "agents:\n  - agent_name: alpha\n    agent_card_params:\n      model: gpt-4o\n    litellm_params:\n      temperature: 0.5\n    tpm_limit: 5\n    rpm_limit: 0\n    session_tpm_limit: null\n    enabled: false\n    extra_headers:\n      - x-one\n",
    );
    let (registry, ports) = registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    let agents = registry.get_agent_list(None);
    assert_eq!(agents.len(), 1);
    let alpha = &agents[0];
    assert_eq!(alpha.tpm_limit, Some(5));
    assert_eq!(alpha.rpm_limit, Some(0));
    assert_eq!(alpha.session_tpm_limit, None);
    assert!(!alpha.enabled.0);
    assert_eq!(alpha.extra_headers, Some(vec![String::from("x-one")]));
    let temperature = alpha
        .litellm_params
        .as_ref()
        .and_then(|params| params.get("temperature"))
        .map(|raw| raw.get());
    assert_eq!(temperature, Some("0.5"));
}

#[tokio::test]
async fn boot_agents_loads_agent_list_when_agents_is_absent() {
    let config = config_from_yaml(
        "agent_list:\n  - agent_name: alpha\n    agent_card_params:\n      model: gpt-4o\n",
    );
    let (registry, ports) = registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    assert_eq!(names(&registry), vec![String::from("alpha")]);
}

#[tokio::test]
async fn boot_agents_returns_the_loader_error() {
    let config = config_from_yaml(
        "agents:\n  - agent_name: gamma\n    agent_card_params:\n      model: gpt-4o\n    team_id: team\n",
    );
    let (registry, ports) = registries();
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "agents failed");
    let (step, source) = step_of(error);
    assert_eq!(step, "agents");
    assert_eq!(source, "config agent entry has an unknown key `team_id`");
    assert!(names(&registry).is_empty());
}

#[tokio::test]
async fn boot_agents_non_list_is_refused_with_the_loader_error() {
    let config = config_from_yaml("agents: hello\n");
    let (registry, ports) = registries();
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    let (step, source) = step_of(error);
    assert_eq!(step, "agents");
    assert_eq!(source, "agent_config must be a list of dictionaries");
    assert!(names(&registry).is_empty());
}

#[tokio::test]
async fn boot_agents_empty_list_boots() {
    let config = config_from_yaml("agents: []\n");
    let (registry, ports) = registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    assert!(names(&registry).is_empty());
}

#[tokio::test]
async fn boot_unbuilt_mcp_tools() {
    let config = config_from_yaml("mcp_tools:\n  - name: one\n");
    let (_registry, ports) = registries();
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "mcp_tools failed");
    let (step, source) = step_of(error);
    assert_eq!(step, "mcp_tools");
    assert_eq!(
        source,
        "mcp_tools is set in the config, but its support is not built yet"
    );
}

#[tokio::test]
async fn boot_unbuilt_mcp_servers() {
    let config = config_from_yaml("mcp_servers:\n  - server_name: one\n");
    let (_registry, ports) = registries();
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "mcp_servers failed");
    let (step, source) = step_of(error);
    assert_eq!(step, "mcp_servers");
    assert_eq!(
        source,
        "mcp_servers is set in the config, but its support is not built yet"
    );
}

const ONE_STORE: &str = "vector_store_registry:\n  - vector_store_name: docs\n    litellm_params:\n      vector_store_id: vs-1\n      custom_llm_provider: openai\n      vector_store_description: team docs\n";

#[tokio::test]
async fn vectors_config_store_creates_the_registry() {
    let config = config_from_yaml(ONE_STORE);
    let (vectors, ports) = vector_registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    assert_eq!(store_ids(&vectors), Some(vec![String::from("vs-1")]));
    let stores = vectors.stores.read().unwrap();
    let store = stores.as_ref().unwrap().store_by_id("vs-1").unwrap();
    assert_eq!(store.vector_store_name.as_deref(), Some("docs"));
    assert_eq!(store.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(store.vector_store_description.as_deref(), Some("team docs"));
    assert_eq!(store.is_config, Some(true));
    drop(stores);
    assert!(vectors.indexes.read().unwrap().is_none());
}

#[tokio::test]
async fn vectors_missing_id_returns_the_registry_error_and_keeps_earlier_entries() {
    let config = config_from_yaml(
        "vector_store_registry:\n  - vector_store_name: docs\n    litellm_params:\n      vector_store_id: vs-1\n      custom_llm_provider: openai\n  - vector_store_name: broken\n    litellm_params:\n      custom_llm_provider: openai\n  - vector_store_name: later\n    litellm_params:\n      vector_store_id: vs-3\n      custom_llm_provider: openai\n",
    );
    let (vectors, ports) = vector_registries();
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "vector_store_registry failed");
    let (step, source) = step_of(error);
    assert_eq!(step, "vector_store_registry");
    assert_eq!(
        source,
        "vector_store_id is required for initializing vector store, got vector_store_id=None"
    );
    assert_eq!(store_ids(&vectors), Some(vec![String::from("vs-1")]));
}

#[tokio::test]
async fn vectors_existing_registry_keeps_its_stores_and_appends() {
    let (vectors, ports) = vector_registries();
    load_non_llm_configs(&config_from_yaml(ONE_STORE), None, &ports)
        .await
        .unwrap();
    let second = config_from_yaml(
        "vector_store_registry:\n  - vector_store_name: wiki\n    litellm_params:\n      vector_store_id: vs-2\n      custom_llm_provider: bedrock\n",
    );
    load_non_llm_configs(&second, None, &ports).await.unwrap();
    assert_eq!(
        store_ids(&vectors),
        Some(vec![String::from("vs-1"), String::from("vs-2")])
    );
}

#[tokio::test]
async fn vectors_empty_list_creates_no_registry() {
    let config = config_from_yaml("vector_store_registry: []\n");
    let (vectors, ports) = vector_registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    assert_eq!(store_ids(&vectors), None);
}

#[tokio::test]
async fn vectors_non_list_is_refused_under_the_step() {
    let config = config_from_yaml("vector_store_registry:\n  vector_store_name: docs\n");
    let (vectors, ports) = vector_registries();
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    let (step, _source) = step_of(error);
    assert_eq!(step, "vector_store_registry");
    assert_eq!(store_ids(&vectors), None);
}

#[tokio::test]
async fn boot_unbuilt_keys_left_empty() {
    let config = config_from_yaml("mcp_tools: []\nmcp_servers: {}\nvector_store_registry: []\n");
    let (registry, ports) = registries();
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    assert!(names(&registry).is_empty());
}

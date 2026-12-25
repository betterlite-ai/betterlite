#![cfg(test)]

use std::fs;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::server_registries::vectors::VectorStores;

use super::BootRegistries;
use super::test_support::{loaded_config, mcp_registry};
use crate::config_boot::error::ConfigBootError;
use crate::config_boot::non_llm::load_non_llm_configs;
use crate::config_boot::test_support::config_from_yaml;

fn empty_ports(agents: Arc<AgentRegistry>, vectors: Arc<VectorStores>) -> BootRegistries {
    let config = loaded_config("{}");
    let hooks = Arc::new(PythonHooks::new(None));
    BootRegistries::new(agents, Vec::new(), mcp_registry(&config), hooks, vectors)
}

fn registries() -> (Arc<AgentRegistry>, BootRegistries) {
    let registry = Arc::new(AgentRegistry::default());
    let ports = empty_ports(Arc::clone(&registry), Arc::default());
    (registry, ports)
}

fn vector_registries() -> (Arc<VectorStores>, BootRegistries) {
    let vectors = Arc::new(VectorStores::default());
    let ports = empty_ports(Arc::new(AgentRegistry::default()), Arc::clone(&vectors));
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

const TWO_SERVERS: &str = "mcp_servers:\n  github:\n    url: https://mcp.example.com/mcp\n    transport: http\n  linear:\n    url: https://linear.example.com/mcp\n    transport: http\nlitellm_settings:\n  mcp_aliases:\n    gh: github\n";

#[tokio::test]
async fn mcp_servers_with_an_alias_land_in_the_registry() {
    let loaded = loaded_config(TWO_SERVERS);
    let mcp = mcp_registry(&loaded);
    let ports = BootRegistries::new(
        Arc::new(AgentRegistry::default()),
        Vec::new(),
        Arc::clone(&mcp),
        Arc::new(PythonHooks::new(None)),
        Arc::default(),
    );
    load_non_llm_configs(&config_from_yaml(TWO_SERVERS), None, &ports)
        .await
        .unwrap();
    let held = mcp.servers.read().await;
    let servers = held.get_registry();
    assert_eq!(servers.len(), 2);
    let names = mcp.config_servers.read().unwrap();
    assert_eq!(names.len(), 2);
    let github = &names[&servers[0].fields.server_id];
    assert_eq!(github.fields.server_name.as_deref(), Some("github"));
    assert_eq!(github.fields.alias.as_deref(), Some("gh"));
    let linear = &names[&servers[1].fields.server_id];
    assert_eq!(linear.fields.server_name.as_deref(), Some("linear"));
    assert_eq!(linear.fields.alias, None);
}

#[tokio::test]
async fn mcp_servers_list_is_refused_as_the_mcp_servers_step() {
    let (_registry, ports) = registries();
    let config = config_from_yaml("mcp_servers:\n  - server_name: one\n");
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    let (step, source) = step_of(error);
    assert_eq!(step, "mcp_servers");
    assert!(
        source.starts_with("mcp_servers must be a mapping"),
        "{source}"
    );
}

#[tokio::test]
async fn mcp_tools_import_their_handler_next_to_the_config_file() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.yaml");
    let source = "def run():\n    return \"ran\"\n";
    fs::write(directory.path().join("b9997_tools.py"), source).unwrap();
    let yaml = "mcp_tools:\n  - name: first\n    description: runs\n    handler: b9997_tools.run\n";
    fs::write(&config_path, yaml).unwrap();
    let loaded = loaded_config(yaml);
    let mcp = mcp_registry(&loaded);
    let ports = BootRegistries::new(
        Arc::new(AgentRegistry::default()),
        loaded.sections.mcp_tools.entries.clone(),
        Arc::clone(&mcp),
        Arc::new(PythonHooks::new(Some(config_path.clone()))),
        Arc::default(),
    );
    load_non_llm_configs(&config_from_yaml(yaml), Some(&config_path), &ports)
        .await
        .unwrap();
    let names: Vec<String> = mcp
        .tools
        .list_tools(None)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(names, ["first"]);
}

#[tokio::test]
async fn mcp_tools_import_failure_is_the_mcp_tools_step() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.yaml");
    let yaml = "mcp_tools:\n  - {name: first, description: runs, handler: json.dumps}\n  - {name: missing, description: fails, handler: b9997_missing.run}\n  - {name: later, description: skipped, handler: json.loads}\n";
    fs::write(&config_path, yaml).unwrap();
    let loaded = loaded_config(yaml);
    let ports = BootRegistries::new(
        Arc::new(AgentRegistry::default()),
        loaded.sections.mcp_tools.entries.clone(),
        mcp_registry(&loaded),
        Arc::new(PythonHooks::new(Some(config_path.clone()))),
        Arc::default(),
    );
    let error = load_non_llm_configs(&config_from_yaml(yaml), Some(&config_path), &ports)
        .await
        .unwrap_err();
    let (step, source) = step_of(error);
    assert_eq!(step, "mcp_tools");
    assert!(source.contains("b9997_missing.run"), "{source}");
    let tools = ports.mcp.tools.list_tools(None);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "first");
}

#[tokio::test]
async fn mcp_null_aliases_leave_the_server_unaliased() {
    let (_agents, ports) = registries();
    let config = config_from_yaml(
        "mcp_servers:\n  docs: {url: https://docs.example.org/mcp, transport: http}\nlitellm_settings:\n  mcp_aliases: null\n",
    );
    load_non_llm_configs(&config, None, &ports).await.unwrap();
    let held = ports.mcp.servers.read().await;
    let servers = held.get_registry();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].fields.alias, None);
}

#[tokio::test]
async fn mcp_bad_aliases_fail_the_servers_step() {
    let (_agents, ports) = registries();
    let config = config_from_yaml(
        "mcp_servers:\n  docs: {url: https://docs.example.org/mcp, transport: http}\nlitellm_settings:\n  mcp_aliases: [help]\n",
    );
    let error = load_non_llm_configs(&config, None, &ports)
        .await
        .unwrap_err();
    let (step, source) = step_of(error);
    assert_eq!(step, "mcp_servers");
    assert!(source.contains("litellm_settings.mcp_aliases"), "{source}");
    assert!(ports.mcp.servers.read().await.get_registry().is_empty());
}

use std::sync::Arc;

use betterlite_auth::agent_policy::AgentKillSwitchAuth;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};

use super::support::{AgentDatabase, capture_async_logs, dead_store, state, state_with_general};
use crate::registry_read_through::resyncs::{AgentSync as _, DbObjects as _, ObjectType};
use crate::shared_ports::agents::{ProxyDbObjects, RegistryAgentSync, SharedAgents};

const INSERT_AGENT: &str = r#"INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, agent_card_params, created_by, updated_by)
    VALUES ('agent-1', 'support', '{}'::jsonb, 'creator', 'creator')"#;

const INSERT_AGENT_WITH_SWITCH: &str = r#"INSERT INTO "LiteLLM_AgentsTable"
    (agent_id, agent_name, agent_card_params, kill_switch, created_by, updated_by)
    VALUES ('agent-1', 'support', '{}'::jsonb,
            '{"url": "https://agent.example/stop", "auth": {"type": "bearer", "token": "tok-secret"}}'::jsonb,
            'creator', 'creator')"#;

fn registered(agent_id: &str, agent_name: &str) -> PolicyAgent {
    serde_json::from_str(&format!(
        r#"{{"agent_id": "{agent_id}", "agent_name": "{agent_name}", "agent_card_params": {{}}}}"#
    ))
    .expect("a policy agent")
}

#[tokio::test]
async fn agents_cached_key_skips_the_database() {
    let registry = Arc::new(AgentRegistry::default());
    registry.register_agent(registered("agent-1", "support"));
    let sync = RegistryAgentSync {
        registry: Arc::clone(&registry),
        db: Some(dead_store()),
    };
    assert!(sync.cached("agent-1").await);
    assert!(sync.cached("support").await);
    assert!(!sync.cached("absent").await);
    assert!(
        sync.load_locked("agent-1")
            .await
            .expect("a cached id never reaches the database")
    );
    assert!(
        sync.load_locked("support")
            .await
            .expect("a cached name never reaches the database")
    );
}

#[tokio::test]
async fn agents_read_nothing_when_the_database_is_off() {
    let sync = RegistryAgentSync {
        registry: Arc::new(AgentRegistry::default()),
        db: None,
    };
    assert!(!sync.cached("agent-1").await);
    assert!(!sync.load_locked("agent-1").await.expect("no database"));
}

#[tokio::test]
async fn agents_loads_a_missing_agent_by_id_then_by_name() {
    let database = AgentDatabase::start().await;
    database.run(INSERT_AGENT_WITH_SWITCH).await;
    let registry = Arc::new(AgentRegistry::default());
    let sync = RegistryAgentSync {
        registry: Arc::clone(&registry),
        db: Some(database.store()),
    };
    assert!(sync.load_locked("agent-1").await.expect("the row by id"));
    let by_id = registry
        .get_agent_by_id("agent-1")
        .expect("registered by id");
    assert_eq!(by_id.agent_name, "support");
    let switch = by_id.kill_switch.expect("the column restores the switch");
    assert!(matches!(
        switch.auth,
        Some(AgentKillSwitchAuth::Bearer { .. })
    ));

    let named = Arc::new(AgentRegistry::default());
    let fallback = RegistryAgentSync {
        registry: Arc::clone(&named),
        db: Some(database.store()),
    };
    assert!(
        fallback
            .load_locked("support")
            .await
            .expect("the row by name")
    );
    assert!(named.get_agent_by_name("support").is_some());
    assert!(!fallback.load_locked("absent").await.expect("no row"));
    database.close().await;
}

#[tokio::test]
async fn agents_load_locked_registers_once() {
    let database = AgentDatabase::start().await;
    database.run(INSERT_AGENT).await;
    let registry = Arc::new(AgentRegistry::default());
    let sync = RegistryAgentSync {
        registry: Arc::clone(&registry),
        db: Some(database.store()),
    };
    assert!(sync.load_locked("support").await.expect("the first read"));
    assert!(sync.load_locked("support").await.expect("the cached read"));
    assert_eq!(registry.get_agent_list(None).len(), 1);
    database.close().await;
}

#[test]
fn agents_db_objects_follow_the_config_and_the_supported_kinds() {
    let objects = ProxyDbObjects {
        config: Arc::new(state(
            r#"{"store_model_in_db": true, "supported_db_objects": ["agents"]}"#,
            false,
        )),
        has_client: true,
    };
    assert!(objects.has_client());
    assert!(objects.store_model_in_db());
    assert!(objects.should_load(ObjectType::Agents));
    assert!(!objects.should_load(ObjectType::Models));
    assert!(!objects.should_load(ObjectType::Guardrails));
    assert!(objects.enabled(ObjectType::Agents));
    let off = ProxyDbObjects {
        config: Arc::new(state("{}", false)),
        has_client: true,
    };
    assert!(!off.store_model_in_db());
    assert!(!off.enabled(ObjectType::Agents));
    let no_client = ProxyDbObjects {
        config: Arc::new(state("{}", true)),
        has_client: false,
    };
    assert!(!no_client.has_client());
    assert!(!no_client.enabled(ObjectType::Agents));
}

#[tokio::test]
async fn agents_shared_read_through_resyncs_only_with_a_client() {
    let without = SharedAgents::new(
        Arc::new(AgentRegistry::default()),
        None,
        Arc::new(state_with_general("{}")),
    );
    let (found, quiet) = capture_async_logs(without.read_through.attempt("absent")).await;
    assert!(!found);
    assert!(
        !quiet
            .iter()
            .any(|line| line.message.contains("registry read-through failed"))
    );

    let with_dead_client = SharedAgents::new(
        Arc::new(AgentRegistry::default()),
        Some(dead_store()),
        Arc::new(state_with_general("{}")),
    );
    let (missing, loud) = capture_async_logs(with_dead_client.read_through.attempt("absent")).await;
    assert!(!missing);
    assert!(
        loud.iter()
            .any(|line| line.message.contains("registry read-through failed"))
    );
}

#[tokio::test]
async fn agents_shared_read_through_stays_off_without_store_model_in_db() {
    let shared = SharedAgents::new(
        Arc::new(AgentRegistry::default()),
        Some(dead_store()),
        Arc::new(state("{}", false)),
    );
    let (found, quiet) = capture_async_logs(shared.read_through.attempt("absent")).await;
    assert!(!found);
    assert!(
        !quiet
            .iter()
            .any(|line| line.message.contains("registry read-through failed"))
    );
}

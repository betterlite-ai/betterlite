#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use reqwest::Client;
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;

use super::locked::{initialize_guardrail, reinitialize_guardrail};
use super::{HandlerSettings, InMemoryGuardrailHandler};
use crate::guardrail_registry::tests::{factories, guardrail};
use crate::hook_registry::ports::HookPorts;
use crate::mcp_jwt_signer_init::JwtSignerSlot;

const AGENT_ID: &str = "agent-1";
const AGENT_PARAMS: &str = r#"{"guardrail":"agent_365","mode":"pre_mcp_call"}"#;
const READ_LIMIT: Duration = Duration::from_secs(5);

fn agent_secrets() -> LiveSecrets {
    let environment = BTreeMap::from([
        ("AGENT365_TENANT_ID".to_owned(), "tenant".to_owned()),
        ("AGENT365_CLIENT_ID".to_owned(), "client".to_owned()),
        ("AGENT365_CLIENT_SECRET".to_owned(), "secret".to_owned()),
    ]);
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

fn agent_handler(secrets: &LiveSecrets) -> Arc<RwLock<InMemoryGuardrailHandler>> {
    let ports = HookPorts {
        secrets: secrets.clone(),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        router_present: true,
        slot: Arc::new(JwtSignerSlot::new()),
        registered: Arc::new(Mutex::new(Vec::new())),
        client: Client::default(),
    };
    let handler = InMemoryGuardrailHandler::new(
        factories().with_hooks(ports),
        Box::new(BTreeMap::<String, String>::new()),
        HandlerSettings::default(),
    );
    Arc::new(RwLock::new(handler))
}

// the read runs on its own task, so a build that held the registry guard would leave it waiting
async fn held_name(handler: &Arc<RwLock<InMemoryGuardrailHandler>>) -> Option<String> {
    let reading = Arc::clone(handler);
    let mut read = JoinSet::new();
    read.spawn(async move {
        let registry = reading.read().await;
        registry
            .get_guardrail_by_id(AGENT_ID)
            .map(|held| held.guardrail_name.clone())
    });
    timeout(READ_LIMIT, read.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn build_outside_guard_reinitialize_lets_a_read_finish_then_replaces_the_entry() {
    let secrets = agent_secrets();
    let handler = agent_handler(&secrets);
    let original = guardrail(Some(AGENT_ID), "agent-check", AGENT_PARAMS);
    initialize_guardrail(&handler, original, GuardrailDefinitionLocation::Config)
        .await
        .unwrap();
    let barrier = secrets.environment.lock().await;
    let building = Arc::clone(&handler);
    let mut tasks = JoinSet::new();
    let rebuild = tasks.spawn(async move {
        let renamed = guardrail(Some(AGENT_ID), "agent-renamed", AGENT_PARAMS);
        reinitialize_guardrail(&building, &renamed, GuardrailDefinitionLocation::Db).await
    });
    yield_now().await;
    assert_eq!(held_name(&handler).await.as_deref(), Some("agent-check"));
    drop(
        handler
            .try_write()
            .expect("the rebuild holds no registry guard while it builds"),
    );
    assert!(!rebuild.is_finished());
    drop(barrier);
    let installed = tasks.join_next().await.unwrap().unwrap().unwrap().unwrap();
    assert_eq!(installed.guardrail_name, "agent-renamed");
    assert_eq!(held_name(&handler).await.as_deref(), Some("agent-renamed"));
    assert_eq!(
        handler.read().await.get_source(AGENT_ID),
        Some(GuardrailDefinitionLocation::Db)
    );
}

#[tokio::test]
async fn build_outside_guard_initialize_lets_a_read_finish_then_installs_the_entry() {
    let secrets = agent_secrets();
    let handler = agent_handler(&secrets);
    let barrier = secrets.environment.lock().await;
    let building = Arc::clone(&handler);
    let mut tasks = JoinSet::new();
    let first_build = tasks.spawn(async move {
        let fresh = guardrail(Some(AGENT_ID), "agent-check", AGENT_PARAMS);
        initialize_guardrail(&building, fresh, GuardrailDefinitionLocation::Config).await
    });
    yield_now().await;
    assert_eq!(held_name(&handler).await, None);
    assert!(!first_build.is_finished());
    drop(barrier);
    tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(held_name(&handler).await.as_deref(), Some("agent-check"));
    assert_eq!(handler.read().await.all_callbacks().count(), 1);
}

#[tokio::test]
async fn build_outside_guard_initialize_keeps_an_entry_installed_while_it_built() {
    let secrets = agent_secrets();
    let handler = agent_handler(&secrets);
    let barrier = secrets.environment.lock().await;
    let building = Arc::clone(&handler);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let fresh = guardrail(Some(AGENT_ID), "agent-check", AGENT_PARAMS);
        initialize_guardrail(&building, fresh, GuardrailDefinitionLocation::Config).await
    });
    yield_now().await;
    let bedrock = guardrail(
        Some(AGENT_ID),
        "bedrock-first",
        r#"{"guardrail":"bedrock","mode":"pre_call"}"#,
    );
    initialize_guardrail(&handler, bedrock, GuardrailDefinitionLocation::Db)
        .await
        .unwrap();
    drop(barrier);
    let kept = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(kept.guardrail_name, "bedrock-first");
    assert_eq!(held_name(&handler).await.as_deref(), Some("bedrock-first"));
    assert_eq!(handler.read().await.all_callbacks().count(), 1);
}

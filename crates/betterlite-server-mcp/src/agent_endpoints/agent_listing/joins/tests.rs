#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_redact::structured::SensitiveDataMasker;
use rust_decimal::Decimal;

use super::{JoinError, join, mark_public};
use crate::agent_credentials::response::{JwtAgentSettings, redact_sensitive_agent_fields};
use crate::agent_endpoints::agent_reads::access::AgentRegistryAccess;
use crate::agent_endpoints::agent_reads::{AgentKeyRow, AgentReadError, AgentReads, AgentSpendRow};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn agent(agent_id: &str) -> AgentResponse {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_id}","agent_card_params":{{}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn spend_row(agent_id: &str, spend: f64) -> AgentSpendRow {
    AgentSpendRow {
        agent_id: String::from(agent_id),
        spend,
    }
}

fn key_row(agent_id: &str, token: &str) -> AgentKeyRow {
    AgentKeyRow {
        agent_id: String::from(agent_id),
        token: String::from(token),
        key_alias: Some(format!("alias-{token}")),
        key_name: Some(format!("name-{token}")),
    }
}

#[derive(Default)]
struct FakeReads {
    spend: Vec<AgentSpendRow>,
    keys: Vec<AgentKeyRow>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl FakeReads {
    fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl AgentReads for FakeReads {
    fn has_database(&self) -> bool {
        true
    }

    async fn spend_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentSpendRow>, AgentReadError> {
        lock(&self.calls).push(format!("spend:{agent_ids:?}"));
        Ok(self.spend.clone())
    }

    async fn key_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError> {
        lock(&self.calls).push(format!("keys:{agent_ids:?}"));
        Ok(self.keys.clone())
    }

    async fn agent_row(&self, _agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError> {
        Ok(None)
    }
}

#[derive(Default)]
struct FakeRegistry {
    aliases: BTreeMap<String, BTreeSet<String>>,
}

impl FakeRegistry {
    fn with_legacy(mut self, stable: &str, legacy: &str) -> Self {
        self.aliases
            .entry(String::from(stable))
            .or_default()
            .insert(String::from(legacy));
        self
    }
}

impl AgentRegistryAccess for FakeRegistry {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        let mut ids = self.aliases.get(agent_id).cloned().unwrap_or_default();
        ids.insert(String::from(agent_id));
        ids
    }

    fn get_agent_by_id(&self, _agent_id: &str) -> Option<PolicyAgent> {
        None
    }
}

#[tokio::test]
async fn spend_sums_the_rows_of_every_alias_id() {
    let registry = FakeRegistry::default().with_legacy("agent-1", "legacy-1");
    let reads = FakeReads {
        spend: vec![spend_row("agent-1", 0.1), spend_row("legacy-1", 0.2)],
        keys: Vec::new(),
        calls: Arc::default(),
    };
    let mut agents = vec![agent("agent-1")];
    join::<AgentSpendRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    assert_eq!(agents[0].spend, Some(Decimal::new(3, 1)));
    assert_eq!(reads.calls(), vec!["spend:[\"agent-1\", \"legacy-1\"]"]);
}

#[tokio::test]
async fn spend_is_read_for_all_agents_in_one_call() {
    let registry = FakeRegistry::default();
    let reads = FakeReads::default();
    let mut agents = vec![agent("agent-1"), agent("agent-2")];
    join::<AgentSpendRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    assert_eq!(reads.calls(), vec!["spend:[\"agent-1\", \"agent-2\"]"]);
}

#[tokio::test]
async fn an_agent_without_a_row_keeps_its_spend() {
    let registry = FakeRegistry::default();
    let reads = FakeReads {
        spend: vec![spend_row("agent-1", 2.0)],
        keys: Vec::new(),
        calls: Arc::default(),
    };
    let mut kept = agent("agent-2");
    kept.spend = Some(Decimal::new(7, 1));
    let mut refreshed = agent("agent-1");
    refreshed.spend = Some(Decimal::new(1, 0));
    let mut agents = vec![kept, refreshed];
    join::<AgentSpendRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    assert_eq!(agents[0].spend, Some(Decimal::new(7, 1)));
    assert_eq!(agents[1].spend, Some(Decimal::new(2, 0)));
}

#[tokio::test]
async fn an_empty_list_runs_no_read() {
    let registry = FakeRegistry::default();
    let reads = FakeReads::default();
    let mut agents: Vec<AgentResponse> = Vec::new();
    join::<AgentSpendRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    join::<AgentKeyRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    assert!(reads.calls().is_empty());
}

#[tokio::test]
async fn a_non_finite_spend_is_an_error() {
    let registry = FakeRegistry::default();
    let reads = FakeReads {
        spend: vec![spend_row("agent-1", f64::NAN)],
        keys: Vec::new(),
        calls: Arc::default(),
    };
    let mut agents = vec![agent("agent-1")];
    let error = join::<AgentSpendRow>(&mut agents, &registry, &reads)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the stored spend NaN is not a decimal");
    assert!(matches!(&error, JoinError::Spend { .. }));
}

#[tokio::test]
async fn a_spend_sum_past_the_decimal_maximum_is_an_error() {
    let registry = FakeRegistry::default();
    let reads = FakeReads {
        spend: vec![spend_row("agent-1", 5.0e28), spend_row("agent-1", 5.0e28)],
        keys: Vec::new(),
        calls: Arc::default(),
    };
    let mut agents = vec![agent("agent-1")];
    let error = join::<AgentSpendRow>(&mut agents, &registry, &reads)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "the spend sum overflows");
    assert!(matches!(&error, JoinError::Overflow));
}

#[tokio::test]
async fn keys_come_from_alias_ids_in_string_order() {
    let registry = FakeRegistry::default()
        .with_legacy("agent-1", "legacy-a")
        .with_legacy("agent-1", "legacy-b");
    let reads = FakeReads {
        spend: Vec::new(),
        keys: vec![
            key_row("legacy-b", "token-b"),
            key_row("agent-1", "token-stable"),
            key_row("legacy-a", "token-a"),
        ],
        calls: Arc::default(),
    };
    let mut agents = vec![agent("agent-1")];
    join::<AgentKeyRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    let tokens: Vec<&str> = agents[0]
        .keys
        .as_ref()
        .unwrap()
        .iter()
        .map(|key| key.token.as_str())
        .collect();
    assert_eq!(tokens, vec!["token-stable", "token-a", "token-b"]);
    assert_eq!(
        reads.calls(),
        vec!["keys:[\"agent-1\", \"legacy-a\", \"legacy-b\"]"]
    );
}

#[tokio::test]
async fn keys_are_none_without_a_matching_row() {
    let registry = FakeRegistry::default();
    let reads = FakeReads::default();
    let mut source = agent("agent-1");
    source.keys = Some(Vec::new());
    let mut agents = vec![source];
    join::<AgentKeyRow>(&mut agents, &registry, &reads)
        .await
        .unwrap();
    assert!(agents[0].keys.is_none());
}

#[test]
fn public_is_true_only_for_a_shared_group_id() {
    let registry = FakeRegistry::default().with_legacy("agent-1", "legacy-1");
    let mut agents = vec![agent("agent-1"), agent("agent-2")];
    mark_public(&mut agents, Some(&[String::from("legacy-1")]), &registry);
    assert_eq!(
        agents[0].litellm_params.as_ref().unwrap().get("is_public"),
        Some(&AgentJson::Bool(true))
    );
    assert_eq!(
        agents[1].litellm_params.as_ref().unwrap().get("is_public"),
        Some(&AgentJson::Bool(false))
    );
}

#[test]
fn public_is_false_for_an_empty_or_absent_group_list() {
    let registry = FakeRegistry::default();
    let mut agents = vec![agent("agent-1"), agent("agent-2")];
    mark_public(&mut agents, Some(&[]), &registry);
    mark_public(&mut agents, None, &registry);
    assert_eq!(
        agents[0].litellm_params.as_ref().unwrap().get("is_public"),
        Some(&AgentJson::Bool(false))
    );
    assert_eq!(
        agents[1].litellm_params.as_ref().unwrap().get("is_public"),
        Some(&AgentJson::Bool(false))
    );
}

#[test]
fn the_public_flag_survives_redaction() {
    let registry = FakeRegistry::default();
    let mut agents = vec![agent("agent-1")];
    mark_public(&mut agents, Some(&[String::from("agent-1")]), &registry);
    let jwt = JwtAgentSettings {
        enabled: false,
        agent_id_field_set: false,
    };
    let masker = SensitiveDataMasker::with_patterns(Vec::<String>::new(), Vec::<String>::new());
    let redacted = redact_sensitive_agent_fields(&agents, false, jwt, &masker).unwrap();
    assert_eq!(
        redacted[0]["litellm_params"]["is_public"],
        AgentJson::Bool(true)
    );
}

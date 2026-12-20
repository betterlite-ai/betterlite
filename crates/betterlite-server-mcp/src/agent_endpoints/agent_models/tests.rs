#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use chrono::{DateTime, Utc};

use super::{
    AgentModelGroup, AgentModelInfo, AgentModelInfoDetails, AgentModelLitellmParams, group_for,
    group_row, json_row, model_info, model_rows,
};
use crate::agent_endpoints::agent_reads::access::{AgentAccessPolicy, AgentRegistryAccess};

fn policy_agent(agent_id: &str, agent_name: &str) -> PolicyAgent {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_name}","agent_card_params":{{}}}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn dated_agent(agent_id: &str, agent_name: &str) -> PolicyAgent {
    let text = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"{agent_name}","agent_card_params":{{}},"created_by":"creator","created_at":"2026-01-02T03:04:05Z","updated_at":"2026-01-03T04:05:06Z"}}"#
    );
    serde_json::from_str(&text).unwrap()
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

enum Resolution {
    Unrestricted,
    Restricted(BTreeSet<String>),
    Failure,
}

struct FakeAccess {
    resolution: Resolution,
}

impl FakeAccess {
    fn restricted(ids: &[&str]) -> Self {
        Self {
            resolution: Resolution::Restricted(ids.iter().map(|id| (*id).to_owned()).collect()),
        }
    }
}

#[async_trait]
impl AgentAccessPolicy for FakeAccess {
    async fn accessible(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Vec<PolicyAgent>, AgentAccessError> {
        Ok(Vec::new())
    }

    async fn allowed(
        &self,
        _agent_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        Ok(false)
    }

    async fn resolved(&self, _auth: &UserAPIKeyAuth) -> Result<AgentAccess, AgentAccessError> {
        match &self.resolution {
            Resolution::Unrestricted => Ok(AgentAccess::Unrestricted),
            Resolution::Restricted(ids) => Ok(AgentAccess::Restricted(ids.clone())),
            Resolution::Failure => Err(AgentAccessError::PolicyUnavailable),
        }
    }
}

#[derive(Default)]
struct FakeRegistry {
    agents: BTreeMap<String, PolicyAgent>,
}

impl FakeRegistry {
    fn with(mut self, id: &str, agent: PolicyAgent) -> Self {
        self.agents.insert(String::from(id), agent);
        self
    }
}

impl AgentRegistryAccess for FakeRegistry {
    fn ids_for_agent(&self, agent_id: &str) -> BTreeSet<String> {
        BTreeSet::from([String::from(agent_id)])
    }

    fn get_agent_by_id(&self, agent_id: &str) -> Option<PolicyAgent> {
        self.agents.get(agent_id).cloned()
    }
}

#[tokio::test]
async fn restricted_access_lists_groups_in_string_order() {
    let registry = FakeRegistry::default()
        .with("agent-2", policy_agent("agent-2", "planner"))
        .with("agent-1", policy_agent("agent-1", "summarizer"));
    let access = FakeAccess::restricted(&["agent-2", "agent-1"]);
    let groups = model_rows(&access, &registry, &caller(), "model_group/info", group_for).await;
    assert_eq!(
        groups,
        vec![
            AgentModelGroup {
                model_group: String::from("a2a/summarizer"),
                mode: String::from("chat"),
                providers: vec![String::from("a2a")],
            },
            AgentModelGroup {
                model_group: String::from("a2a/planner"),
                mode: String::from("chat"),
                providers: vec![String::from("a2a")],
            },
        ]
    );
}

#[tokio::test]
async fn a_legacy_grant_lists_the_stable_agent_and_a_missing_id_adds_nothing() {
    let registry = FakeRegistry::default().with("legacy-1", policy_agent("agent-1", "planner"));
    let access = FakeAccess::restricted(&["legacy-1", "missing"]);
    let groups = model_rows(&access, &registry, &caller(), "model_group/info", group_for).await;
    assert_eq!(
        groups,
        vec![AgentModelGroup {
            model_group: String::from("a2a/planner"),
            mode: String::from("chat"),
            providers: vec![String::from("a2a")],
        }]
    );
}

#[tokio::test]
async fn two_grants_that_resolve_to_one_agent_list_it_twice() {
    let registry = FakeRegistry::default()
        .with("agent-1", policy_agent("agent-1", "planner"))
        .with("legacy-1", policy_agent("agent-1", "planner"));
    let access = FakeAccess::restricted(&["agent-1", "legacy-1"]);
    let infos = model_rows(&access, &registry, &caller(), "v2/model/info", model_info).await;
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0].model_info.id, "agent-1");
    assert_eq!(infos[1].model_info.id, "agent-1");
}

#[tokio::test]
async fn unrestricted_access_adds_no_rows() {
    let registry = FakeRegistry::default().with("agent-1", policy_agent("agent-1", "planner"));
    let access = FakeAccess {
        resolution: Resolution::Unrestricted,
    };
    assert!(
        model_rows(&access, &registry, &caller(), "model_group/info", group_for)
            .await
            .is_empty()
    );
    assert!(
        model_rows(&access, &registry, &caller(), "v2/model/info", model_info)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_failed_access_resolution_adds_no_rows() {
    let registry = FakeRegistry::default().with("agent-1", policy_agent("agent-1", "planner"));
    let access = FakeAccess {
        resolution: Resolution::Failure,
    };
    assert!(
        model_rows(&access, &registry, &caller(), "model_group/info", group_for)
            .await
            .is_empty()
    );
    assert!(
        model_rows(&access, &registry, &caller(), "v2/model/info", model_info)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn infos_carry_the_agent_model_info_shape() {
    let registry = FakeRegistry::default().with("agent-1", dated_agent("agent-1", "planner"));
    let access = FakeAccess::restricted(&["agent-1"]);
    let infos = model_rows(&access, &registry, &caller(), "v2/model/info", model_info).await;
    let info = infos.first().expect("the agent row");
    assert_eq!(info.model_name, "a2a/planner");
    assert_eq!(
        info.litellm_params,
        AgentModelLitellmParams {
            model: String::from("a2a/planner"),
            custom_llm_provider: String::from("a2a"),
        }
    );
    assert_eq!(info.model_info.id, "agent-1");
    assert_eq!(info.model_info.mode, "chat");
    assert!(info.model_info.db_model);
    assert_eq!(info.model_info.created_by.as_deref(), Some("creator"));
    assert_eq!(
        info.model_info.created_at,
        Some("2026-01-02T03:04:05Z".parse::<DateTime<Utc>>().unwrap())
    );
    assert_eq!(
        info.model_info.updated_at,
        Some("2026-01-03T04:05:06Z".parse::<DateTime<Utc>>().unwrap())
    );
}

#[tokio::test]
async fn an_unrepresentable_record_still_lists_with_null_timestamps() {
    let text =
        r#"{"agent_id":"agent-1","agent_name":"planner","agent_card_params":{"unexpected":true}}"#;
    let source: PolicyAgent = serde_json::from_str(text).unwrap();
    let registry = FakeRegistry::default().with("agent-1", source);
    let access = FakeAccess::restricted(&["agent-1"]);
    let infos = model_rows(&access, &registry, &caller(), "v2/model/info", model_info).await;
    assert_eq!(infos[0].model_name, "a2a/planner");
    assert!(infos[0].model_info.created_at.is_none());
    assert!(infos[0].model_info.updated_at.is_none());
}

#[test]
fn the_group_row_keeps_the_declared_fields_and_defaults() {
    let row = group_row(AgentModelGroup {
        model_group: String::from("a2a/planner"),
        mode: String::from("chat"),
        providers: vec![String::from("a2a")],
    });
    assert_eq!(row.model_group, "a2a/planner");
    assert_eq!(row.mode.as_deref(), Some("chat"));
    assert_eq!(row.providers, vec![String::from("a2a")]);
    assert!(row.max_input_tokens.is_none());
    assert_eq!(row.supported_openai_params, Some(Vec::new()));
}

#[test]
fn the_info_row_writes_litellm_key_order() {
    let row = json_row(AgentModelInfo {
        model_name: String::from("a2a/planner"),
        litellm_params: AgentModelLitellmParams {
            model: String::from("a2a/planner"),
            custom_llm_provider: String::from("a2a"),
        },
        model_info: AgentModelInfoDetails {
            id: String::from("agent-1"),
            mode: String::from("chat"),
            db_model: true,
            created_by: Some(String::from("creator")),
            created_at: Some("2026-01-02T03:04:05Z".parse::<DateTime<Utc>>().unwrap()),
            updated_at: None,
        },
    });
    assert_eq!(
        serde_json::to_string(&row).unwrap(),
        r#"{"model_name":"a2a/planner","litellm_params":{"model":"a2a/planner","custom_llm_provider":"a2a"},"model_info":{"id":"agent-1","mode":"chat","db_model":true,"created_by":"creator","created_at":"2026-01-02T03:04:05Z","updated_at":null}}"#
    );
}

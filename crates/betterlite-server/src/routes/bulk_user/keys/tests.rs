#![cfg(test)]

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::bulk_user_write::user_row::UserRow;
use betterlite_server_management::user_bulk_create::key::KeyInput;
use rust_decimal::Decimal;

use super::key_input;
use crate::key_persistence::input::{GenerateKeyInput, TableName};

#[test]
fn key_fields_preserve_explicit_values() {
    let row: UserRow = serde_json::from_str(
        r#"{
        "user_id":"owner","team_id":"team","agent_id":"agent","duration":"1d",
        "key_alias":"alias","models":["model"],"blocked":false,"spend":2,
        "object_permission_id":"permission","metadata":{"tag":"meta"},
        "aliases":{"alias":"model"},"config":{"timeout":3},"permissions":{"read":true},
        "model_max_budget":{"model":4},"max_parallel_requests":5,"tpm_limit":6,"rpm_limit":7,
        "allowed_cache_controls":["no-cache"],"budget_fallbacks":{"model":["fallback"]},
        "model_rpm_limit":{"model":8},"model_tpm_limit":{"model":9},
        "mcp_rpm_limit":{"mcp":10},"tag_rpm_limit":{"tag":11},
        "guardrails":["guard"],"policies":["policy"],"prompts":["prompt"]
    }"#,
    )
    .unwrap();
    let input = key_input(&KeyInput::from(&row));
    assert_eq!(input.table_name, Some(TableName::Key));
    assert_eq!(input.user_id.as_deref(), Some("owner"));
    assert_eq!(input.team_id.as_deref(), Some("team"));
    assert_eq!(input.agent_id.as_deref(), Some("agent"));
    assert_eq!(input.duration.as_deref(), Some("1d"));
    assert_eq!(input.key_alias.as_deref(), Some("alias"));
    assert_eq!(input.models, ["model"]);
    assert_eq!(input.blocked, Some(false));
    assert_eq!(input.spend, Decimal::from(2_i32));
    assert_eq!(input.object_permission_id.as_deref(), Some("permission"));
    assert_maps(&input);
    assert_limits(&input);
}

fn assert_maps(input: &GenerateKeyInput) {
    assert_eq!(
        input.metadata.0.as_ref().unwrap().get("tag"),
        Some(&JsonData::String("meta".to_owned()))
    );
    assert_eq!(
        input.aliases.0.as_ref().unwrap().get("alias"),
        Some(&JsonData::String("model".to_owned()))
    );
    assert_eq!(
        input.config.0.as_ref().unwrap().get("timeout"),
        Some(&serde_json::from_str::<JsonData>("3").unwrap())
    );
    assert_eq!(
        input.permissions.0.as_ref().unwrap().get("read"),
        Some(&JsonData::Bool(true))
    );
    assert_eq!(
        input.model_max_budget.0.as_ref().unwrap().get("model"),
        Some(&serde_json::from_str::<JsonData>("4").unwrap())
    );
}

fn assert_limits(input: &GenerateKeyInput) {
    assert_eq!(input.max_parallel_requests, Some(5));
    assert_eq!(input.tpm_limit, Some(6));
    assert_eq!(input.rpm_limit, Some(7));
    assert_eq!(
        input.allowed_cache_controls,
        [JsonData::String("no-cache".to_owned())]
    );
    assert_eq!(
        input
            .budget_fallbacks
            .as_ref()
            .unwrap()
            .get("model")
            .unwrap(),
        &["fallback"]
    );
    assert_eq!(
        input.model_rpm_limit.as_ref().unwrap().get("model"),
        Some(&serde_json::from_str::<JsonData>("8").unwrap())
    );
    assert_eq!(
        input.model_tpm_limit.as_ref().unwrap().get("model"),
        Some(&serde_json::from_str::<JsonData>("9").unwrap())
    );
    assert_eq!(input.mcp_rpm_limit.as_ref().unwrap().get("mcp"), Some(&10));
    assert_eq!(input.tag_rpm_limit.as_ref().unwrap().get("tag"), Some(&11));
    assert_eq!(input.guardrails.as_ref().unwrap(), &["guard"]);
    assert_eq!(input.policies.as_ref().unwrap(), &["policy"]);
    assert_eq!(input.prompts.as_ref().unwrap(), &["prompt"]);
}

#[test]
fn key_defaults_do_not_become_user_budget() {
    let row: UserRow =
        serde_json::from_str(r#"{"user_id":"owner","max_budget":20,"budget_duration":"1d"}"#)
            .unwrap();
    let input = key_input(&KeyInput::from(&row));
    assert_eq!(input.spend, Decimal::ZERO);
    assert!(input.duration.is_none());
    assert!(input.key_max_budget.is_none());
    assert!(input.max_budget.is_none());
    assert!(input.budget_duration.is_none());
    assert!(input.metadata.0.unwrap().is_empty());
    assert!(input.models.is_empty());
}

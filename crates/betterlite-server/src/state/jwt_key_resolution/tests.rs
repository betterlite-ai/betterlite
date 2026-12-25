#![cfg(test)]

use betterlite_auth::jwt_key_resolution::ports::NewKey;
use betterlite_db::budget_permission_rows::JsonData;

use super::generate_input;
use crate::key_persistence::input::{RequestType, TableName};

#[test]
fn generate_input_matches_the_b893_contract() {
    let input = generate_input(&NewKey {
        team_id: Some("team-1"),
        user_id: Some("user-1"),
        organization_id: Some("org-1"),
        agent_id: Some("agent-1"),
        metadata_claim_field: "role",
        metadata_claim_value: "admin",
    });
    assert_eq!(input.request_type, RequestType::Key);
    assert_eq!(input.table_name, Some(TableName::Key));
    assert_eq!(input.user_id.as_deref(), Some("user-1"));
    assert_eq!(input.team_id.as_deref(), Some("team-1"));
    assert_eq!(input.organization_id.as_deref(), Some("org-1"));
    assert_eq!(input.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(input.router_settings, None);
    let metadata = input.metadata.0.expect("the metadata map is present");
    assert_eq!(metadata.len(), 3);
    assert_eq!(metadata.get("auto_registered"), Some(&JsonData::Bool(true)));
    assert_eq!(
        metadata.get("jwt_claim_field"),
        Some(&JsonData::String("role".to_owned()))
    );
    assert_eq!(
        metadata.get("jwt_claim_value"),
        Some(&JsonData::String("admin".to_owned()))
    );
}

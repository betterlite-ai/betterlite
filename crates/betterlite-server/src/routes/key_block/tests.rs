#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_management::key_block::ports::UpdatedToken;

use super::record::prisma_record;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot as AuditSinkSlot;
use crate::state::auth_key_lookup::Slot;
use crate::state::auth_key_lookup::tests::shared_config;

#[tokio::test]
async fn block_route_evicts_through_the_slot_invalidation() {
    let state = state_for(&shared_config());
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let shared = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the installed slot hands out its writer");
    let built = super::deps::build(&state);
    let invalidation = built
        .invalidation
        .invalidation
        .as_ref()
        .expect("the route holds the shared writer");
    assert!(Arc::ptr_eq(invalidation, &shared));
}

#[test]
fn block_route_audits_through_the_shared_pipeline() {
    let state = state_for(&shared_config());
    let built = super::deps::build(&state);
    let parts = AuditSinkSlot::parts(&state);
    assert!(Arc::ptr_eq(&built.audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(&built.audit.scheduler, &parts.scheduler));
}

fn row(fields: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(fields).expect("a token row")
}

fn object(body: JsonData) -> BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = body else {
        panic!("the record is an object");
    };
    fields
}

#[test]
fn unblock_answers_the_prisma_record() {
    let updated = UpdatedToken {
        token: row(r#"{"token": "sk-target", "org_id": "org-1", "blocked": false}"#),
        policies: vec![JsonData::String(String::from("policy-one"))],
    };
    let fields = object(prisma_record(&updated).expect("the record renders"));
    assert_eq!(
        fields.get("organization_id"),
        Some(&JsonData::String(String::from("org-1")))
    );
    assert!(!fields.contains_key("org_id"));
    assert_eq!(
        fields.get("policies"),
        Some(&JsonData::Array(vec![JsonData::String(String::from(
            "policy-one"
        ))]))
    );
    assert_eq!(
        fields.get("token"),
        Some(&JsonData::String(String::from("sk-target")))
    );
    assert_eq!(fields.get("blocked"), Some(&JsonData::Bool(false)));
    assert_eq!(
        fields.get("litellm_organization_table"),
        Some(&JsonData::Null)
    );
    assert_eq!(fields.get("litellm_project_table"), Some(&JsonData::Null));
    assert_eq!(fields.get("jwt_key_mappings"), Some(&JsonData::Null));
    assert_eq!(fields.get("litellm_budget_table"), Some(&JsonData::Null));
    assert_eq!(fields.get("object_permission"), Some(&JsonData::Null));
}

#[test]
fn unblock_answers_a_null_organization_and_no_policies() {
    let updated = UpdatedToken {
        token: row(r#"{"token": "sk-target"}"#),
        policies: Vec::new(),
    };
    let fields = object(prisma_record(&updated).expect("the record renders"));
    assert_eq!(fields.get("organization_id"), Some(&JsonData::Null));
    assert_eq!(fields.get("policies"), Some(&JsonData::Array(Vec::new())));
}

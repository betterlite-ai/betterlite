use std::collections::BTreeMap;

use crate::attachment::AttachmentRegistry;
use crate::pipeline::json_value::JsonValue;
use crate::records::JsonObject;
use crate::registry::PolicyRegistry;
use crate::values::{ModelPatterns, PolicyCondition};

use super::resolved::get_all_resolved_policies;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoliciesSummary {
    pub initialized: bool,
    pub policy_count: usize,
    pub attachment_count: usize,
    pub policies: BTreeMap<String, PolicySummary>,
    pub attachments: Vec<AttachmentSummary>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PolicySummary {
    pub inherit: Option<String>,
    pub description: Option<String>,
    pub guardrails_add: Vec<String>,
    pub guardrails_remove: Vec<String>,
    pub condition: Option<JsonObject>,
    pub resolved_guardrails: Vec<String>,
    pub inheritance_chain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentSummary {
    pub policy: String,
    pub scope: Option<String>,
    pub teams: Option<Vec<String>>,
    pub keys: Option<Vec<String>>,
    pub models: Option<Vec<String>>,
}

// get_policies_summary: an uninitialized policy registry answers the empty shape, whatever attachments hold
#[must_use]
pub fn get_policies_summary(
    policy_registry: &PolicyRegistry,
    attachment_registry: &AttachmentRegistry,
) -> PoliciesSummary {
    if !policy_registry.initialized {
        return PoliciesSummary::default();
    }
    let resolved = get_all_resolved_policies(&policy_registry.policies, None);
    let mut policies = BTreeMap::new();
    for (policy_name, resolved_policy) in &resolved {
        let policy = policy_registry.policies.get(policy_name);
        policies.insert(
            policy_name.clone(),
            PolicySummary {
                inherit: policy.and_then(|found| found.inherit.clone()),
                description: policy.and_then(|found| found.description.clone()),
                guardrails_add: policy.map_or_else(Vec::new, |found| found.guardrails.get_add()),
                guardrails_remove: policy
                    .map_or_else(Vec::new, |found| found.guardrails.get_remove()),
                condition: policy
                    .and_then(|found| found.condition.as_ref())
                    .map(condition_object),
                resolved_guardrails: resolved_policy.guardrails.clone(),
                inheritance_chain: resolved_policy.inheritance_chain.clone(),
            },
        );
    }
    PoliciesSummary {
        initialized: true,
        policy_count: resolved.len(),
        attachment_count: attachment_registry.attachments.len(),
        policies,
        attachments: attachment_registry
            .attachments
            .iter()
            .map(|attachment| AttachmentSummary {
                policy: attachment.policy.clone(),
                scope: attachment.scope.clone(),
                teams: attachment.teams.clone(),
                keys: attachment.keys.clone(),
                models: attachment.models.clone(),
            })
            .collect(),
    }
}

// condition.model_dump(): the one field the model declares, None included
fn condition_object(condition: &PolicyCondition) -> JsonObject {
    let model = match &condition.model {
        None => JsonValue::Null,
        Some(ModelPatterns::One(pattern)) => JsonValue::String(pattern.clone()),
        Some(ModelPatterns::Many(patterns)) => {
            JsonValue::Array(patterns.iter().cloned().map(JsonValue::String).collect())
        }
    };
    BTreeMap::from([("model".to_owned(), model)])
}

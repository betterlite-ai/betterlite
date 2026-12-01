use std::collections::{BTreeMap, BTreeSet};

use crate::attachment::AttachmentRegistry;
use crate::context::PolicyMatchContext;
use crate::inheritance::resolve_policy_guardrails;
use crate::matcher::{policies_matching_conditions, policy_applies};
use crate::records::resolution::{PolicyMatchDetail, PolicyResolveResponse};
use crate::registry::PolicyRegistry;

// resolve_policies_for_context: attachment matches first, then the condition filter and the per-policy resolve
#[must_use]
pub fn resolve_context(
    context: &PolicyMatchContext,
    registry: &PolicyRegistry,
    attachments: &AttachmentRegistry,
) -> PolicyResolveResponse {
    let uninitialized = BTreeMap::new();
    let policies = if registry.initialized {
        &registry.policies
    } else {
        &uninitialized
    };
    let applies = |policy_name: &str| policy_applies(policy_name, context, policies);
    let matches = attachments.attached_policy_matches(context, Some(&applies));
    if matches.is_empty() {
        return PolicyResolveResponse::default();
    }
    let names: Vec<String> = matches
        .iter()
        .map(|attachment_match| attachment_match.policy_name.clone())
        .collect();
    let condition_matches = policies_matching_conditions(&names, context, policies);
    let mut guardrails = BTreeSet::new();
    let mut matched_policies = Vec::new();
    for attachment_match in matches {
        if !condition_matches.contains(&attachment_match.policy_name) {
            continue;
        }
        let resolved = resolve_policy_guardrails(
            &attachment_match.policy_name,
            &registry.policies,
            Some(context),
        );
        guardrails.extend(resolved.guardrails.iter().cloned());
        matched_policies.push(PolicyMatchDetail {
            policy_name: attachment_match.policy_name,
            matched_via: attachment_match.matched_via,
            guardrails_added: resolved.guardrails,
        });
    }
    PolicyResolveResponse {
        effective_guardrails: guardrails.into_iter().collect(),
        matched_policies,
    }
}

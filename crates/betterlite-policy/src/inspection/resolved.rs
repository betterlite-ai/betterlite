use std::collections::BTreeMap;

use crate::context::{PolicyMatchContext, ResolvedPolicy};
use crate::inheritance::resolve_policy_guardrails;
use crate::values::Policy;

// PolicyResolver.get_all_resolved_policies: one resolve per policy, keyed by the same names
#[must_use]
pub fn get_all_resolved_policies(
    policies: &BTreeMap<String, Policy>,
    context: Option<&PolicyMatchContext>,
) -> BTreeMap<String, ResolvedPolicy> {
    let mut resolved = BTreeMap::new();
    for policy_name in policies.keys() {
        resolved.insert(
            policy_name.clone(),
            resolve_policy_guardrails(policy_name, policies, context),
        );
    }
    resolved
}

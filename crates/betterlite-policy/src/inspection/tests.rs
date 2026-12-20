#![cfg(test)]

use std::collections::BTreeMap;

use crate::attachment::AttachmentRegistry;
use crate::context::PolicyMatchContext;
use crate::pipeline::json_value::JsonValue;
use crate::records::JsonObject;
use crate::registry::PolicyRegistry;
use crate::values::{ModelPatterns, Policy, PolicyAttachment, PolicyCondition, PolicyGuardrails};

use super::resolve::resolve_context;
use super::resolved::get_all_resolved_policies;
use super::summary::get_policies_summary;

fn texts(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| String::from(*value)).collect()
}

fn policy(add: &[&str]) -> Policy {
    Policy {
        inherit: None,
        description: None,
        guardrails: PolicyGuardrails {
            add: Some(texts(add)),
            remove: None,
        },
        condition: None,
        pipeline: None,
    }
}

fn with_model_condition(mut policy: Policy, model: &str) -> Policy {
    policy.condition = Some(PolicyCondition {
        model: Some(ModelPatterns::One(model.to_owned())),
    });
    policy
}

fn policy_map(entries: Vec<(&str, Policy)>) -> BTreeMap<String, Policy> {
    entries
        .into_iter()
        .map(|(name, entry)| (name.to_owned(), entry))
        .collect()
}

fn registry(policies: BTreeMap<String, Policy>) -> PolicyRegistry {
    PolicyRegistry {
        policies,
        config_policies: BTreeMap::new(),
        sources: BTreeMap::new(),
        policies_by_id: BTreeMap::new(),
        initialized: true,
    }
}

fn attachment(policy_name: &str) -> PolicyAttachment {
    PolicyAttachment {
        policy: policy_name.to_owned(),
        scope: None,
        teams: None,
        keys: None,
        models: None,
        tags: None,
        priority: None,
        default: false,
    }
}

fn attachment_registry(attachments: Vec<PolicyAttachment>) -> AttachmentRegistry {
    AttachmentRegistry {
        attachments,
        config_attachments: Vec::new(),
        initialized: true,
    }
}

fn context(team_alias: Option<&str>, model: Option<&str>) -> PolicyMatchContext {
    PolicyMatchContext {
        team_alias: team_alias.map(str::to_owned),
        key_alias: None,
        model: model.map(str::to_owned),
        tags: None,
    }
}

#[test]
fn resolved_returns_one_entry_per_policy_with_its_chain_guardrails() {
    let mut child = policy(&["alpha"]);
    child.inherit = Some("parent".to_owned());
    let policies = policy_map(vec![("child", child), ("parent", policy(&["beta"]))]);
    let resolved = get_all_resolved_policies(&policies, None);
    assert_eq!(
        resolved.keys().cloned().collect::<Vec<String>>(),
        ["child", "parent"]
    );
    assert_eq!(resolved["child"].guardrails, ["alpha", "beta"]);
    assert_eq!(resolved["child"].inheritance_chain, ["parent", "child"]);
    assert_eq!(resolved["parent"].guardrails, ["beta"]);
}

#[test]
fn resolved_applies_conditions_only_with_a_context() {
    let policies = policy_map(vec![(
        "healthcare",
        with_model_condition(policy(&["pii"]), "gpt-4"),
    )]);
    let without = get_all_resolved_policies(&policies, None);
    assert_eq!(without["healthcare"].guardrails, ["pii"]);
    let missing = get_all_resolved_policies(&policies, Some(&context(None, Some("claude"))));
    assert!(missing["healthcare"].guardrails.is_empty());
    let matching = get_all_resolved_policies(&policies, Some(&context(None, Some("gpt-4"))));
    assert_eq!(matching["healthcare"].guardrails, ["pii"]);
}

#[test]
fn resolved_applies_remove_after_add_across_the_chain() {
    let mut child = policy(&["beta"]);
    child.inherit = Some("parent".to_owned());
    child.guardrails.remove = Some(texts(&["alpha"]));
    let policies = policy_map(vec![("child", child), ("parent", policy(&["alpha"]))]);
    let resolved = get_all_resolved_policies(&policies, None);
    assert_eq!(resolved["child"].guardrails, ["beta"]);
    assert_eq!(resolved["parent"].guardrails, ["alpha"]);
}

#[test]
fn summary_is_empty_when_the_policy_registry_is_uninitialized() {
    let attachments = attachment_registry(vec![attachment("p")]);
    let summary = get_policies_summary(&PolicyRegistry::default(), &attachments);
    assert!(!summary.initialized);
    assert_eq!(summary.policy_count, 0);
    assert_eq!(summary.attachment_count, 0);
    assert!(summary.policies.is_empty());
    assert!(summary.attachments.is_empty());
}

#[test]
fn summary_counts_and_describes_policies() {
    let mut described = policy(&["beta"]);
    described.inherit = Some("other".to_owned());
    described.description = Some("base".to_owned());
    described.guardrails.remove = Some(texts(&["legacy"]));
    described.condition = Some(PolicyCondition {
        model: Some(ModelPatterns::Many(texts(&["gpt-4", "gpt-4o"]))),
    });
    let policies = policy_map(vec![("base", described), ("other", policy(&[]))]);
    let summary = get_policies_summary(&registry(policies), &AttachmentRegistry::default());
    assert!(summary.initialized);
    assert_eq!(summary.policy_count, 2);
    assert_eq!(summary.attachment_count, 0);
    let base = &summary.policies["base"];
    assert_eq!(base.inherit.as_deref(), Some("other"));
    assert_eq!(base.description.as_deref(), Some("base"));
    assert_eq!(base.guardrails_add, ["beta"]);
    assert_eq!(base.guardrails_remove, ["legacy"]);
    assert_eq!(base.resolved_guardrails, ["beta"]);
    assert_eq!(base.inheritance_chain, ["other", "base"]);
    assert_eq!(
        base.condition,
        Some(JsonObject::from([(
            "model".to_owned(),
            JsonValue::Array(vec![
                JsonValue::String("gpt-4".to_owned()),
                JsonValue::String("gpt-4o".to_owned()),
            ]),
        )]))
    );
}

#[test]
fn summary_describes_attachments() {
    let mut scoped = attachment("base");
    scoped.scope = Some("*".to_owned());
    scoped.teams = Some(texts(&["team-a"]));
    scoped.keys = Some(texts(&["key-a"]));
    scoped.models = Some(texts(&["gpt-4"]));
    let attachments = attachment_registry(vec![scoped, attachment("other")]);
    let summary = get_policies_summary(
        &registry(policy_map(vec![("base", policy(&[]))])),
        &attachments,
    );
    assert!(summary.initialized);
    assert_eq!(summary.policy_count, 1);
    assert_eq!(summary.attachment_count, 2);
    assert_eq!(summary.attachments[0].policy, "base");
    assert_eq!(summary.attachments[0].scope.as_deref(), Some("*"));
    assert_eq!(summary.attachments[0].teams, Some(texts(&["team-a"])));
    assert_eq!(summary.attachments[0].keys, Some(texts(&["key-a"])));
    assert_eq!(summary.attachments[0].models, Some(texts(&["gpt-4"])));
    assert_eq!(summary.attachments[1].scope, None);
}

#[test]
fn summary_resolves_without_a_context() {
    let policies = policy_map(vec![(
        "healthcare",
        with_model_condition(policy(&["pii"]), "gpt-4"),
    )]);
    let summary = get_policies_summary(&registry(policies), &AttachmentRegistry::default());
    assert_eq!(summary.policies["healthcare"].resolved_guardrails, ["pii"]);
    assert_eq!(
        summary.policies["healthcare"].condition,
        Some(JsonObject::from([(
            "model".to_owned(),
            JsonValue::String("gpt-4".to_owned()),
        )]))
    );
}

#[test]
fn summary_condition_is_null_for_an_absent_or_empty_model() {
    let mut bare = policy(&[]);
    bare.condition = Some(PolicyCondition { model: None });
    let policies = policy_map(vec![("bare", bare), ("plain", policy(&["pii"]))]);
    let summary = get_policies_summary(&registry(policies), &AttachmentRegistry::default());
    assert_eq!(
        summary.policies["bare"].condition,
        Some(JsonObject::from([("model".to_owned(), JsonValue::Null)]))
    );
    assert_eq!(summary.policies["plain"].condition, None);
}

#[test]
fn resolve_context_without_matches_answers_empty_lists() {
    let response = resolve_context(
        &context(Some("team-a"), None),
        &registry(policy_map(vec![("p", policy(&["pii"]))])),
        &AttachmentRegistry::default(),
    );
    assert!(response.effective_guardrails.is_empty());
    assert!(response.matched_policies.is_empty());
}

#[test]
fn resolve_context_drops_matched_policies_whose_conditions_fail() {
    let policies = policy_map(vec![
        (
            "conditional",
            with_model_condition(policy(&["pii"]), "gpt-4"),
        ),
        ("open", policy(&["audit"])),
    ]);
    let attachments = attachment_registry(vec![attachment("conditional"), attachment("open")]);
    let response = resolve_context(
        &context(None, Some("claude")),
        &registry(policies),
        &attachments,
    );
    assert_eq!(
        response
            .matched_policies
            .iter()
            .map(|entry| entry.policy_name.as_str())
            .collect::<Vec<&str>>(),
        ["open"]
    );
}

#[test]
fn resolve_context_reports_matched_via_and_sorted_effective_guardrails() {
    let policies = policy_map(vec![
        ("wide", policy(&["zeta"])),
        ("team", policy(&["alpha"])),
    ]);
    let mut scoped = attachment("team");
    scoped.teams = Some(texts(&["team-a"]));
    let attachments = attachment_registry(vec![attachment("wide"), scoped]);
    let response = resolve_context(
        &context(Some("team-a"), None),
        &registry(policies),
        &attachments,
    );
    assert_eq!(response.effective_guardrails, ["alpha", "zeta"]);
    assert_eq!(response.matched_policies[0].policy_name, "wide");
    assert_eq!(response.matched_policies[0].matched_via, "scope:default");
    assert_eq!(response.matched_policies[0].guardrails_added, ["zeta"]);
    assert_eq!(response.matched_policies[1].policy_name, "team");
    assert_eq!(response.matched_policies[1].matched_via, "team:team-a");
    assert_eq!(response.matched_policies[1].guardrails_added, ["alpha"]);
}

#[test]
fn resolve_context_with_an_uninitialized_policy_registry_matches_nothing() {
    let attachments = attachment_registry(vec![attachment("p")]);
    let response = resolve_context(
        &context(None, None),
        &PolicyRegistry::default(),
        &attachments,
    );
    assert!(response.matched_policies.is_empty());
}

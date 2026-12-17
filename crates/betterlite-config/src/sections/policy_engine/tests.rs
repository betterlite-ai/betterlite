#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::error::PolicyEngineError;
use super::records::{
    AttachmentRecord, ConditionRecord, GuardrailLists, GuardrailsRecord, ModelPatterns,
    PipelineAction, PipelineMode, PipelineRecord, PolicyRecord, StepRecord,
};
use super::{Settings, decode_policy_settings};
use crate::loader::{ConfigError, ConfigLoader};

fn lookup(variables: &[(&str, &str)]) -> BTreeMap<String, String> {
    variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn settings(source: &str, variables: &[(&str, &str)]) -> Settings {
    let config = ConfigLoader {
        lookup: lookup(variables),
    }
    .load(source)
    .unwrap();
    config.sections.policy_engine
}

fn load_error(source: &str, variables: &[(&str, &str)]) -> ConfigError {
    ConfigLoader {
        lookup: lookup(variables),
    }
    .load(source)
    .err()
    .expect("the config is refused")
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn bare_policy() -> PolicyRecord {
    PolicyRecord {
        inherit: None,
        description: None,
        guardrails: None,
        condition: None,
        pipeline: None,
    }
}

fn bare_attachment(policy: &str) -> AttachmentRecord {
    AttachmentRecord {
        policy: policy.to_owned(),
        scope: None,
        teams: None,
        keys: None,
        models: None,
        tags: None,
        priority: None,
        default: false,
    }
}

fn step(guardrail: &str) -> StepRecord {
    StepRecord {
        guardrail: guardrail.to_owned(),
        on_fail: PipelineAction::Block,
        on_pass: PipelineAction::Allow,
        on_error: None,
        pass_data: false,
        modify_response_message: None,
    }
}

#[rstest]
#[case::absent("model_list: []\n")]
#[case::null("model_list: []\npolicies: null\npolicy_attachments: null\n")]
#[case::empty("model_list: []\npolicies: {}\npolicy_attachments: []\n")]
fn loads_policy_defaults(#[case] source: &str) {
    let loaded = settings(source, &[]);
    assert_eq!(loaded, Settings::default());
    assert!(loaded.policies.is_empty());
    assert!(loaded.policy_attachments.is_empty());
    assert_eq!(loaded.max_competitor_names, 100);
    assert_eq!(loaded.competitor_temperature.to_bits(), 0.3_f64.to_bits());
}

#[test]
fn loads_bare_policies_in_file_order() {
    let source = "policies:\n  zeta: {}\n  alpha:\n    inherit: zeta\n    description: null\n    guardrails: null\n";
    let loaded = settings(source, &[]);
    let order: Vec<&str> = loaded.policies.keys().map(String::as_str).collect();
    assert_eq!(order, ["zeta", "alpha"]);
    assert_eq!(loaded.policies.get("zeta"), Some(&bare_policy()));
    let alpha = PolicyRecord {
        inherit: Some("zeta".to_owned()),
        ..bare_policy()
    };
    assert_eq!(loaded.policies.get("alpha"), Some(&alpha));
}

#[test]
fn loads_policy_attachments() {
    let source = "policy_attachments:\n  - policy: strict\n    scope: '*'\n    teams: [eng]\n    keys: [ci-*]\n    models: [gpt-4]\n    tags: [health-*]\n    priority: -5\n    default: true\n  - policy: loose\n  - scope: '*'\n  - policy: null\n    default: null\n";
    let loaded = settings(source, &[]);
    let full = AttachmentRecord {
        policy: "strict".to_owned(),
        scope: Some("*".to_owned()),
        teams: Some(names(&["eng"])),
        keys: Some(names(&["ci-*"])),
        models: Some(names(&["gpt-4"])),
        tags: Some(names(&["health-*"])),
        priority: Some(-5),
        default: true,
    };
    let unnamed = AttachmentRecord {
        scope: Some("*".to_owned()),
        ..bare_attachment("")
    };
    assert_eq!(
        loaded.policy_attachments,
        [full, bare_attachment("loose"), unnamed, bare_attachment("")]
    );
}

#[test]
fn loads_policy_pipeline() {
    let source = "policies:\n  tiered:\n    condition:\n      model: gpt-4.*\n    pipeline:\n      steps:\n        - guardrail: strict\n        - guardrail: loose\n          on_fail: next\n          on_pass: modify_response\n          on_error: allow\n          pass_data: true\n          modify_response_message: blocked\n  late:\n    condition:\n      model: [a, b]\n    pipeline:\n      mode: post_call\n      steps:\n        - {guardrail: only, on_fail: null, on_pass: null, pass_data: null}\n";
    let loaded = settings(source, &[]);
    let custom = StepRecord {
        on_fail: PipelineAction::Next,
        on_pass: PipelineAction::ModifyResponse,
        on_error: Some(PipelineAction::Allow),
        pass_data: true,
        modify_response_message: Some("blocked".to_owned()),
        ..step("loose")
    };
    let tiered = PolicyRecord {
        condition: Some(ConditionRecord {
            model: Some(ModelPatterns::One("gpt-4.*".to_owned())),
        }),
        pipeline: Some(PipelineRecord {
            mode: PipelineMode::PreCall,
            steps: vec![step("strict"), custom],
        }),
        ..bare_policy()
    };
    let late = PolicyRecord {
        condition: Some(ConditionRecord {
            model: Some(ModelPatterns::Many(names(&["a", "b"]))),
        }),
        pipeline: Some(PipelineRecord {
            mode: PipelineMode::PostCall,
            steps: vec![step("only")],
        }),
        ..bare_policy()
    };
    assert_eq!(loaded.policies.get("tiered"), Some(&tiered));
    assert_eq!(loaded.policies.get("late"), Some(&late));
}

#[rstest]
#[case::legacy_list("[pii, toxicity]", GuardrailsRecord::Legacy(names(&["pii", "toxicity"])))]
#[case::empty_list("[]", GuardrailsRecord::Legacy(Vec::new()))]
#[case::lists("{add: [pii], remove: [toxicity]}", GuardrailsRecord::Lists(GuardrailLists { add: Some(names(&["pii"])), remove: Some(names(&["toxicity"])) }))]
#[case::empty_lists("{}", GuardrailsRecord::Lists(GuardrailLists { add: None, remove: None }))]
fn loads_legacy_guardrails(#[case] guardrails: &str, #[case] expected: GuardrailsRecord) {
    let source = format!("policies:\n  safety:\n    guardrails: {guardrails}\n");
    let loaded = settings(&source, &[]);
    let policy = loaded.policies.get("safety").unwrap();
    assert_eq!(policy.guardrails.as_ref(), Some(&expected));
}

#[rstest]
#[case::unset(&[], 100, 0.3_f64)]
#[case::empty(&[("MAX_COMPETITOR_NAMES", ""), ("COMPETITOR_LLM_TEMPERATURE", "")], 100, 0.3_f64)]
#[case::explicit(&[("MAX_COMPETITOR_NAMES", "25"), ("COMPETITOR_LLM_TEMPERATURE", "0.7")], 25, 0.7_f64)]
#[case::zero(&[("MAX_COMPETITOR_NAMES", "0"), ("COMPETITOR_LLM_TEMPERATURE", "0")], 0, 0.0_f64)]
#[case::padded(&[("MAX_COMPETITOR_NAMES", " 7 "), ("COMPETITOR_LLM_TEMPERATURE", " 1.5 ")], 7, 1.5_f64)]
#[case::large(&[("MAX_COMPETITOR_NAMES", "5000"), ("COMPETITOR_LLM_TEMPERATURE", "3")], 5000, 3.0_f64)]
fn loads_competitor_environment(
    #[case] variables: &[(&str, &str)],
    #[case] names_limit: usize,
    #[case] temperature: f64,
) {
    let loaded = settings("model_list: []\n", variables);
    assert_eq!(loaded.max_competitor_names, names_limit);
    assert_eq!(
        loaded.competitor_temperature.to_bits(),
        temperature.to_bits()
    );
}

#[rstest]
#[case::policies_list("policies: [strict]\n", "expected mapping start")]
#[case::attachments_map("policy_attachments: {policy: strict}\n", "expected sequence start")]
#[case::unknown_policy_key("policies:\n  strict:\n    colour: red\n", "unknown field `colour`")]
#[case::unknown_guardrail_key(
    "policies:\n  strict:\n    guardrails: {add: [a], extra: [b]}\n",
    "an add/remove mapping or a list of guardrail names"
)]
#[case::scalar_guardrails(
    "policies:\n  strict:\n    guardrails: 5\n",
    "an add/remove mapping or a list of guardrail names"
)]
#[case::empty_steps(
    "policies:\n  strict:\n    pipeline: {steps: []}\n",
    "must list at least 1 step"
)]
#[case::missing_steps(
    "policies:\n  strict:\n    pipeline: {mode: pre_call}\n",
    "must list at least 1 step"
)]
#[case::steps_mapping(
    "policies:\n  strict:\n    pipeline: {steps: {guardrail: a}}\n",
    "expected sequence start"
)]
#[case::unknown_condition_field(
    "policies:\n  strict:\n    condition: {models: [a]}\n",
    "unknown field `models`"
)]
#[case::unknown_pipeline_field(
    "policies:\n  strict:\n    pipeline: {steps: [{guardrail: a}], extra: 1}\n",
    "unknown field `extra`"
)]
#[case::unknown_step_field(
    "policies:\n  strict:\n    pipeline: {steps: [{guardrail: a, pass_date: true}]}\n",
    "unknown field `pass_date`"
)]
#[case::unknown_mode(
    "policies:\n  strict:\n    pipeline: {mode: mid_call, steps: [{guardrail: a}]}\n",
    "unknown variant `mid_call`"
)]
#[case::unknown_action(
    "policies:\n  strict:\n    pipeline: {steps: [{guardrail: a, on_fail: retry}]}\n",
    "unknown variant `retry`"
)]
#[case::step_without_guardrail(
    "policies:\n  strict:\n    pipeline: {steps: [{on_fail: block}]}\n",
    "missing field `guardrail`"
)]
#[case::priority_too_small(
    "policy_attachments:\n  - {policy: strict, priority: -2147483649}\n",
    "invalid i32"
)]
#[case::priority_too_large(
    "policy_attachments:\n  - {policy: strict, priority: 2147483648}\n",
    "invalid i32"
)]
#[case::unknown_attachment_key(
    "policy_attachments:\n  - {policy: strict, team: [a]}\n",
    "unknown field `team`"
)]
fn malformed_policy_settings(#[case] source: &str, #[case] fragment: &str) {
    let error = load_error(source, &[]);
    assert!(matches!(error, ConfigError::Yaml { .. }), "{error:?}");
    assert!(error.to_string().contains(fragment), "{error}");
}

#[rstest]
#[case::count_word("MAX_COMPETITOR_NAMES", "many")]
#[case::count_negative("MAX_COMPETITOR_NAMES", "-1")]
#[case::count_fraction("MAX_COMPETITOR_NAMES", "1.5")]
#[case::temperature_word("COMPETITOR_LLM_TEMPERATURE", "warm")]
fn malformed_policy_settings_environment(#[case] variable: &str, #[case] value: &str) {
    let error = load_error("model_list: []\n", &[(variable, value)]);
    assert!(
        matches!(error, ConfigError::Environment { .. }),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        format!("environment variable {variable} must be a number")
    );
}

#[rstest]
#[case::invalid_utf8(b"policies: \xff\n")]
#[case::truncated(b"policies:\n  strict: {")]
fn malformed_policy_settings_bytes(#[case] source: &[u8]) {
    let error = decode_policy_settings(source, &BTreeMap::<String, String>::new()).unwrap_err();
    assert!(
        matches!(
            error,
            PolicyEngineError::Config {
                source: ConfigError::Yaml { .. }
            }
        ),
        "{error:?}"
    );
}

#[test]
fn rejects_excessive_yaml_depth() {
    let source = format!("other: {}value{}", "[".repeat(80), "]".repeat(80));
    let error =
        decode_policy_settings(source.as_bytes(), &BTreeMap::<String, String>::new()).unwrap_err();
    assert!(
        matches!(
            error,
            PolicyEngineError::Config {
                source: ConfigError::Yaml { .. }
            }
        ),
        "{error:?}"
    );
}

#[test]
fn accepts_both_priority_limits() {
    let source = "policy_attachments:\n  - {priority: -2147483648}\n  - {priority: 2147483647}\n";
    let loaded = settings(source, &[]);
    let priorities: Vec<_> = loaded
        .policy_attachments
        .iter()
        .map(|record| record.priority)
        .collect();
    assert_eq!(priorities, [Some(i32::MIN), Some(i32::MAX)]);
}

#[test]
fn decodes_bytes_like_the_loader() {
    let source = "model_list: []\npolicies:\n  strict:\n    guardrails: [pii]\npolicy_attachments:\n  - policy: strict\n";
    let variables = lookup(&[("MAX_COMPETITOR_NAMES", "9")]);
    let decoded = decode_policy_settings(source.as_bytes(), &variables).unwrap();
    assert_eq!(decoded, settings(source, &[("MAX_COMPETITOR_NAMES", "9")]));
    assert_eq!(decoded.max_competitor_names, 9);
    assert_eq!(decoded.policy_attachments, [bare_attachment("strict")]);
}

#[rstest]
fn replays_policy_settings_corpus(#[files("fuzz/corpus/policy_settings/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    let _decoded = decode_policy_settings(&bytes, &BTreeMap::<String, String>::new());
}

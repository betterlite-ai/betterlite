use std::collections::BTreeMap;

use rstest::rstest;

use crate::errors::HarnessError;
use crate::options::{ClaudeCodeOptions, CodexOptions, HarnessOptions, OpenCodeOptions};
use crate::session::validation::ValidationError;
use crate::session_runtime::registry::{
    HandlerKind, handler_kind, harness_capabilities, uses_model_endpoint, validate_environment_for,
    validate_for,
};
use crate::types::{Capability, Harness, PermissionMode};

use super::support::{config, context, object, settings};

#[rstest]
#[case::claude_code(
    Harness::ClaudeCode,
    &[
        Capability::StructuredOutput,
        Capability::ToolFiltering,
        Capability::Skills,
        Capability::Resume
    ],
    &[
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::Full
    ]
)]
#[case::codex(
    Harness::Codex,
    &[
        Capability::StructuredOutput,
        Capability::Skills,
        Capability::Resume
    ],
    &[PermissionMode::ReadOnly, PermissionMode::Full]
)]
#[case::opencode(
    Harness::OpenCode,
    &[
        Capability::StructuredOutput,
        Capability::ToolFiltering,
        Capability::Skills,
        Capability::Resume
    ],
    &[
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::Full
    ]
)]
#[case::deepagents(
    Harness::DeepAgents,
    &[
        Capability::StructuredOutput,
        Capability::ToolApproval,
        Capability::ToolFiltering,
        Capability::History,
        Capability::CustomTools,
        Capability::Skills,
        Capability::Resume
    ],
    &[
        PermissionMode::ReadOnly,
        PermissionMode::Ask,
        PermissionMode::Edit,
        PermissionMode::Full
    ]
)]
#[test]
fn harness_capabilities_match_each_config(
    #[case] harness: Harness,
    #[case] supported: &'static [Capability],
    #[case] permissions: &'static [PermissionMode],
) {
    let capabilities = harness_capabilities(harness);
    assert_eq!(capabilities.supported, supported.iter().copied().collect());
    assert_eq!(
        capabilities.permission_modes,
        permissions.iter().copied().collect()
    );
}

#[rstest]
#[case::claude_code(Harness::ClaudeCode, true)]
#[case::codex(Harness::Codex, true)]
#[case::opencode(Harness::OpenCode, true)]
#[case::deepagents(Harness::DeepAgents, false)]
#[test]
fn uses_model_endpoint_is_true_only_for_cli_harnesses(
    #[case] harness: Harness,
    #[case] expected: bool,
) {
    assert_eq!(uses_model_endpoint(harness), expected);
}

#[rstest]
#[case::claude_code(Harness::ClaudeCode, HandlerKind::Cli)]
#[case::codex(Harness::Codex, HandlerKind::Cli)]
#[case::opencode(Harness::OpenCode, HandlerKind::Cli)]
#[case::deepagents(Harness::DeepAgents, HandlerKind::InProcess)]
#[test]
fn handler_kind_separates_cli_from_in_process_handlers(
    #[case] harness: Harness,
    #[case] expected: HandlerKind,
) {
    assert_eq!(handler_kind(harness), expected);
}

#[rstest]
#[case::claude_code(Harness::ClaudeCode)]
#[case::codex(Harness::Codex)]
#[case::opencode(Harness::OpenCode)]
#[case::deepagents(Harness::DeepAgents)]
#[test]
fn validate_for_accepts_default_settings(#[case] harness: Harness) {
    validate_for(harness, &config(harness, settings()), true).unwrap();
}

#[rstest]
#[case::claude_code(Harness::ClaudeCode)]
#[case::codex(Harness::Codex)]
#[case::opencode(Harness::OpenCode)]
#[test]
fn validate_for_rejects_a_permission_the_harness_lacks(#[case] harness: Harness) {
    let mut ask = settings();
    ask.permissions = PermissionMode::Ask;
    let error = validate_for(harness, &config(harness, ask), true).unwrap_err();
    assert!(matches!(
        error,
        ValidationError::PermissionUnsupported {
            harness: rejected,
            permission: PermissionMode::Ask,
            ..
        } if rejected == harness
    ));
}

#[test]
fn validate_for_requires_an_approval_handler_only_when_not_interactive() {
    let mut ask = settings();
    ask.permissions = PermissionMode::Ask;
    let deepagents = config(Harness::DeepAgents, ask);
    let error = validate_for(Harness::DeepAgents, &deepagents, false).unwrap_err();
    assert!(matches!(error, ValidationError::ApprovalRequired));
    validate_for(Harness::DeepAgents, &deepagents, true).unwrap();
}

#[rstest]
#[case::claude_code(
    Harness::ClaudeCode,
    HarnessOptions::OpenCode(OpenCodeOptions::default()),
    "ClaudeCodeOptions"
)]
#[case::codex(
    Harness::Codex,
    HarnessOptions::ClaudeCode(ClaudeCodeOptions::default()),
    "CodexOptions"
)]
#[case::opencode(
    Harness::OpenCode,
    HarnessOptions::ClaudeCode(ClaudeCodeOptions::default()),
    "OpenCodeOptions"
)]
#[case::deepagents(
    Harness::DeepAgents,
    HarnessOptions::ClaudeCode(ClaudeCodeOptions::default()),
    "DeepAgentsOptions"
)]
#[test]
fn validate_for_validates_through_the_matching_options(
    #[case] harness: Harness,
    #[case] options: HarnessOptions,
    #[case] expected: &str,
) {
    let mut mismatched = settings();
    mismatched.options = Some(options);
    let error = validate_for(harness, &config(harness, mismatched), true).unwrap_err();
    assert!(matches!(
        error,
        ValidationError::Harness(HarnessError::OptionsMismatch {
            harness: rejected,
            expected: name,
            ..
        }) if rejected == harness && name == expected
    ));
}

#[rstest]
#[case::claude_code(Harness::ClaudeCode)]
#[case::codex(Harness::Codex)]
#[case::opencode(Harness::OpenCode)]
#[case::deepagents(Harness::DeepAgents)]
#[test]
fn validate_environment_for_accepts_a_ready_context(#[case] harness: Harness) {
    validate_environment_for(harness)(&context(&config(harness, settings()))).unwrap();
}

#[test]
fn validate_environment_for_claude_code_rejects_a_managed_env_key() {
    let mut options = ClaudeCodeOptions::default();
    options
        .env
        .insert("ANTHROPIC_API_KEY".to_owned(), "sk-test".to_owned());
    let mut conflicted = settings();
    conflicted.options = Some(HarnessOptions::ClaudeCode(options));
    let error = validate_environment_for(Harness::ClaudeCode)(&context(&config(
        Harness::ClaudeCode,
        conflicted,
    )))
    .unwrap_err();
    assert!(matches!(
        error,
        HarnessError::ClaudeCodeManagedEnv { ref keys } if keys == "ANTHROPIC_API_KEY"
    ));
}

#[test]
fn validate_environment_for_codex_rejects_a_managed_config_key() {
    let options = CodexOptions {
        reasoning_effort: None,
        web_search: false,
        config: object("{\"model\": true}"),
        env: BTreeMap::new(),
    };
    let mut conflicted = settings();
    conflicted.options = Some(HarnessOptions::Codex(options));
    let error =
        validate_environment_for(Harness::Codex)(&context(&config(Harness::Codex, conflicted)))
            .unwrap_err();
    assert!(matches!(
        error,
        HarnessError::ManagedConfigKey { ref key } if key == "model"
    ));
}

#[test]
fn validate_environment_for_opencode_rejects_a_managed_top_level_key() {
    let options = OpenCodeOptions {
        agent: "build".to_owned(),
        config: object("{\"permission\": true}"),
        env: BTreeMap::new(),
    };
    let mut conflicted = settings();
    conflicted.options = Some(HarnessOptions::OpenCode(options));
    let error = validate_environment_for(Harness::OpenCode)(&context(&config(
        Harness::OpenCode,
        conflicted,
    )))
    .unwrap_err();
    assert!(matches!(
        error,
        HarnessError::OpenCodeManagedTopLevelKey { ref key } if key == "permission"
    ));
}

#[test]
fn validate_environment_for_deepagents_requires_a_model() {
    let mut without_model = settings();
    without_model.model = None;
    let error = validate_environment_for(Harness::DeepAgents)(&context(&config(
        Harness::DeepAgents,
        without_model,
    )))
    .unwrap_err();
    assert!(matches!(
        error,
        HarnessError::OptionsMismatch {
            given: "SessionSettings.model",
            harness: Harness::DeepAgents,
            ..
        }
    ));
}

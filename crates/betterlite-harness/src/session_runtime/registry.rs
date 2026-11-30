use crate::context::SessionContext;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::errors::HarnessError;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::session::SessionConfig;
use crate::session::validation::{ValidationError, validate};
use crate::transformation::BaseHarnessConfig as _;
use crate::types::{Capabilities, Capability, Harness};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandlerKind {
    Cli,
    InProcess,
}

#[must_use]
pub fn harness_capabilities(harness: Harness) -> Capabilities {
    match harness {
        Harness::ClaudeCode => ClaudeCodeHarnessConfig.capabilities(),
        Harness::Codex => CodexHarnessConfig.capabilities(),
        Harness::OpenCode => OpenCodeHarnessConfig.capabilities(),
        Harness::DeepAgents => DeepAgentsHarnessConfig.capabilities(),
    }
}

#[must_use]
pub const fn uses_model_endpoint(harness: Harness) -> bool {
    match harness {
        Harness::ClaudeCode => ClaudeCodeHarnessConfig::USES_MODEL_ENDPOINT,
        Harness::Codex => CodexHarnessConfig::USES_MODEL_ENDPOINT,
        Harness::OpenCode => OpenCodeHarnessConfig::USES_MODEL_ENDPOINT,
        Harness::DeepAgents => DeepAgentsHarnessConfig::USES_MODEL_ENDPOINT,
    }
}

#[must_use]
pub const fn handler_kind(harness: Harness) -> HandlerKind {
    match harness {
        Harness::ClaudeCode | Harness::Codex | Harness::OpenCode => HandlerKind::Cli,
        Harness::DeepAgents => HandlerKind::InProcess,
    }
}

pub fn validate_for<S>(
    harness: Harness,
    config: &SessionConfig<S>,
    interactive: bool,
) -> Result<(), ValidationError> {
    match harness {
        Harness::ClaudeCode => validate(config, &ClaudeCodeHarnessConfig, interactive),
        Harness::Codex => validate(config, &CodexHarnessConfig, interactive),
        Harness::OpenCode => validate(config, &OpenCodeHarnessConfig, interactive),
        Harness::DeepAgents => validate(config, &DeepAgentsHarnessConfig, interactive),
    }
}

pub fn validate_environment_for<S>(
    harness: Harness,
    context: &SessionContext<S>,
) -> Result<(), HarnessError> {
    match harness {
        Harness::ClaudeCode => ClaudeCodeHarnessConfig.validate_environment(context),
        Harness::Codex => CodexHarnessConfig.validate_environment(context),
        Harness::OpenCode => OpenCodeHarnessConfig.validate_environment(context),
        Harness::DeepAgents => DeepAgentsHarnessConfig.validate_environment(context),
    }
}

pub(crate) fn check_resume(
    harness: Harness,
    capabilities: &Capabilities,
    resume_from: Option<&str>,
) -> Result<(), HarnessError> {
    if resume_from.is_some() && !capabilities.supported.contains(&Capability::Resume) {
        return Err(HarnessError::CapabilityUnsupported {
            harness,
            capability: Capability::Resume,
        });
    }
    Ok(())
}

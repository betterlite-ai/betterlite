use betterlite_config::sections::guardrail_params::base::OnViolation;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum InitError {
    #[error("MCP Security: guardrail_name is required")]
    MissingName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Violation {
    Alert,
    Block,
}

#[derive(Debug, Clone)]
pub struct McpSecurityArgs {
    pub guardrail_name: String,
    pub event_hook: LitellmParamsMode,
    pub default_on: bool,
    pub on_violation: Violation,
}

pub fn initialize_mcp_security(
    params: &LitellmParams,
    guardrail_name: Option<&str>,
) -> Result<McpSecurityArgs, InitError> {
    let name = guardrail_name
        .filter(|name| !name.is_empty())
        .ok_or(InitError::MissingName)?;
    let fields = &params.base.fields;
    let on_violation = match fields.on_violation {
        Some(OnViolation::Block) => Violation::Block,
        None | Some(OnViolation::Alert | OnViolation::Warn | OnViolation::EndSession) => {
            Violation::Alert
        }
    };
    Ok(McpSecurityArgs {
        guardrail_name: name.to_owned(),
        event_hook: params.mode.clone(),
        default_on: fields.default_on.unwrap_or(false),
        on_violation,
    })
}

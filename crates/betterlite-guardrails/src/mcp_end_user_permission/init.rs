use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;

#[derive(Debug, Clone)]
pub struct McpEndUserPermissionArgs {
    pub guardrail_name: String,
    pub event_hook: LitellmParamsMode,
    pub default_on: bool,
}

#[must_use]
// ast-grep-ignore: no-long-names
pub fn initialize_mcp_end_user_permission(
    params: &LitellmParams,
    guardrail_name: Option<&str>,
) -> McpEndUserPermissionArgs {
    McpEndUserPermissionArgs {
        guardrail_name: guardrail_name.unwrap_or_default().to_owned(),
        event_hook: params.mode.clone(),
        default_on: params.base.fields.default_on.unwrap_or(true),
    }
}

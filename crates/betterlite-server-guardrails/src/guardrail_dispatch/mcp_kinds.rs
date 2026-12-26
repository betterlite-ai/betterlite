mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::mcp_end_user_permission::McpEndUserPermission;
use betterlite_guardrails::mcp_security::McpSecurity;
use betterlite_guardrails::mcp_security::init::McpSecurityArgs;

use super::apply_vendors::contract_live;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::scan_vendors::PRE_CALL_ONLY;
use super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;

// LiteLLM's class defines only apply_guardrail, so the contract hook forwards it and the unified path runs the tool filter
pub(super) fn end_user_permission(ports: &ClassPorts) -> LiveGuardrail {
    let guard = McpEndUserPermission::new(
        Arc::clone(&ports.mcp.end_users),
        Arc::clone(&ports.mcp.access_groups),
    );
    contract_live(guard, "MCPEndUserPermissionGuardrail")
}

pub(super) fn security(
    ports: &ClassPorts,
    args: &McpSecurityArgs,
    base: &GuardrailBase,
) -> LiveGuardrail {
    LiveGuardrail::Vendor(Box::new(SecurityHook(McpSecurity {
        base: base.clone(),
        on_violation: args.on_violation,
        registry: Arc::clone(&ports.mcp.servers),
    })))
}

struct SecurityHook(McpSecurity);

impl VendorHook for SecurityHook {
    fn class_name(&self) -> &'static str {
        "MCPSecurityGuardrail"
    }

    // LiteLLM's class defines only async_pre_call_hook
    fn overrides(&self) -> HookOverrides {
        PRE_CALL_ONLY
    }

    // async_pre_call_hook hands the request back as it came unless block mode raises the 400
    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            self.0.pre_call_hook(data, &BTreeSet::new()).await?;
            Ok(PreCallOutcome::Data(data.clone()))
        })
    }
}

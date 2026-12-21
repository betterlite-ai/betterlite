use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_guardrails::agent_365::enforcement::error::EnforcementError;
use betterlite_guardrails::agent_365::enforcement::pre_mcp_call_hook;
use betterlite_guardrails::agent_365_tokens::poster::{Agent365Poster, HttpPoster};
use betterlite_guardrails::agent_365_tokens::{Agent365Guardrail, Agent365Settings};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_initializers::agent_365::Agent365Args;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::PRE_CALL_ONLY;
use crate::guardrails::callback_caps::traits::HookOverrides;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock as _;

struct Agent365Hook {
    guard: Agent365Guardrail,
}

impl VendorHook for Agent365Hook {
    fn class_name(&self) -> &'static str {
        "Agent365Guardrail"
    }

    fn overrides(&self) -> HookOverrides {
        PRE_CALL_ONLY
    }

    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            let key_alias = SessionRecord::from_auth(key).key_alias;
            let suppressed = BTreeSet::new();
            match pre_mcp_call_hook(
                &self.guard,
                data,
                call_type,
                key_alias.as_deref(),
                &suppressed,
            )
            .await
            {
                Ok(()) => Ok(PreCallOutcome::Data(data.clone())),
                Err(EnforcementError::Guardrail(failure)) => Err(failure),
                Err(EnforcementError::PayloadEncoding { source }) => {
                    Err(GuardrailFailure::Other(source.to_string()))
                }
            }
        })
    }
}

pub(super) fn build(
    ports: &ClassPorts,
    args: &Agent365Args,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let settings = Agent365Settings {
        guardrail_name: args.guardrail_name.clone(),
        tenant_id: args.tenant_id.clone(),
        client_id: args.client_id.clone(),
        client_secret: args.client_secret.clone(),
        request_timeout: Some(args.request_timeout),
        unreachable_fallback: args.unreachable_fallback,
        event_hook: Some(args.event_hook.clone()),
        default_on: args.default_on,
    };
    let poster: Arc<dyn Agent365Poster> = Arc::new(HttpPoster {
        client: ports.client.client.clone(),
    });
    let clock_port = Arc::clone(&ports.clock);
    let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(move || clock_port.now());
    let guard = Agent365Guardrail::new(settings, poster, ports.strict_modes, clock)
        .map_err(ScanVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(Agent365Hook { guard })))
}

#[cfg(test)]
pub(super) fn hook_from_guard(guard: Agent365Guardrail) -> LiveGuardrail {
    LiveGuardrail::Vendor(Box::new(Agent365Hook { guard }))
}

use betterlite_config::sections::guardrail_params::base::UnreachableFallback as ArgsFallback;
use betterlite_guardrails::alice::{AliceGuardrail, AliceGuardrailParams, DEFAULT_TIMEOUT};
use betterlite_guardrails::generic_guardrail_contracts::UnreachableFallback;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_registry::kinds::AliceArgs;

use super::super::apply_vendors::contract_live;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::duration_from_seconds;

pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    args: &AliceArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let params = AliceGuardrailParams {
        api_key: args.base.api_key.clone(),
        api_base: args.base.api_base.clone(),
        unreachable_fallback: Some(match args.unreachable_fallback {
            ArgsFallback::FailClosed => UnreachableFallback::FailClosed,
            ArgsFallback::FailOpen => UnreachableFallback::FailOpen,
        }),
    };
    let timeout = duration_from_seconds(args.base.timeout, "timeout")?.unwrap_or(DEFAULT_TIMEOUT);
    let guard = AliceGuardrail::new(
        params,
        &*ports.environment,
        ports.client.client.clone(),
        timeout,
    )
    .map_err(ScanVendorError::from)?;
    Ok(contract_live(guard, "AliceGuardrail"))
}

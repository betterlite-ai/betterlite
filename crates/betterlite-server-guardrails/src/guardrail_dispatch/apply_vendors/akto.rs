use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::akto_mirroring::{
    self as section, Configured, UnreachableFallback, resolve_connection, resolve_value,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback as ArgsFallback;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_guardrails::akto::AktoMirroring;
use betterlite_guardrails::akto::payload::AktoInputs;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::third_party_hooks_a::akto::apply_guardrail as apply_akto;
use betterlite_guardrails::third_party_hooks_a::error::ThirdPartyHookError;
use betterlite_guardrails::third_party_init_a::akto::AktoArgs;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

const PREFIX: &str = "guardrails.0.litellm_params";

pub(super) fn build(
    ports: &ClassPorts,
    args: &AktoArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let (api_base, api_key) = resolve_connection(
        args.akto_base_url.clone(),
        args.akto_api_key.clone(),
        PREFIX,
        &environment,
    )?;
    let account_id = resolve_value(
        args.akto_account_id.clone(),
        "AKTO_ACCOUNT_ID",
        Some(section::DEFAULT_ACCOUNT_ID),
        &format!("{PREFIX}.akto_account_id"),
        &environment,
    )?;
    let vxlan_id = resolve_value(
        args.akto_vxlan_id.clone(),
        "AKTO_VXLAN_ID",
        Some(section::DEFAULT_VXLAN_ID),
        &format!("{PREFIX}.akto_vxlan_id"),
        &environment,
    )?;
    let guard = AktoMirroring::new(
        Configured {
            guardrail_name: args.name.clone(),
            api_base,
            api_key,
            account_id,
            vxlan_id,
            unreachable_fallback: match args.unreachable_fallback {
                ArgsFallback::FailClosed => UnreachableFallback::FailClosed,
                ArgsFallback::FailOpen => UnreachableFallback::FailOpen,
            },
            timeout: guardrail_timeout(args.guardrail_timeout)?,
        },
        ports.client.client.clone(),
    )?;
    Ok(LiveGuardrail::Vendor(Box::new(AktoHook {
        guard,
        event_hook: args.event_hook.clone(),
    })))
}

pub(super) fn guardrail_timeout(seconds: Option<i64>) -> Result<Duration, ApplyVendorError> {
    match seconds {
        Some(positive @ 1..) => Ok(Duration::from_secs(positive.unsigned_abs())),
        Some(0) | None => Ok(section::DEFAULT_GUARDRAIL_TIMEOUT),
        Some(_) => Err(ApplyVendorError::NegativeTimeout {
            path: format!("{PREFIX}.guardrail_timeout"),
        }),
    }
}

vendor_hook!(AktoHook { guard: AktoMirroring, event_hook: LitellmParamsMode }; "AktoGuardrail";
(hook, inputs, data, input_type, _log) {
    let encode_failure = |error: serde_json::Error| GuardrailFailure::Other(error.to_string());
    let arguments = AktoInputs {
        texts: inputs.texts.clone().unwrap_or_default(),
        model: inputs.model.clone(),
        tools: inputs
            .tools
            .as_ref()
            .map(|value| serde_json::from_slice(&serde_json::to_vec(value)?))
            .transpose()
            .map_err(encode_failure)?,
        tool_calls: inputs
            .tool_calls
            .as_ref()
            .map(|value| serde_json::from_slice(&serde_json::to_vec(value)?))
            .transpose()
            .map_err(encode_failure)?,
        structured_messages: inputs
            .structured_messages
            .as_ref()
            .map(|value| serde_json::from_slice(&serde_json::to_vec(value)?))
            .transpose()
            .map_err(encode_failure)?,
    };
    match apply_akto(&hook.guard, arguments, &*data, input_type, &hook.event_hook).await {
        Ok(_processed) => Ok(inputs),
        Err(ThirdPartyHookError::Rejection { status, detail, .. }) => {
            Err(GuardrailFailure::Http {
                status: status.as_u16(),
                detail: match detail {
                    GuardrailValue::Text(text) => text,
                    other @ (GuardrailValue::Null
                    | GuardrailValue::Boolean(_)
                    | GuardrailValue::SignedInteger(_)
                    | GuardrailValue::UnsignedInteger(_)
                    | GuardrailValue::Decimal(_)
                    | GuardrailValue::Array(_)
                    | GuardrailValue::Object(_)) => serde_json::to_string(&other)
                        .unwrap_or_else(|_error| "Blocked by Akto Guardrails".to_owned()),
                },
            })
        }
        Err(error) => Err(GuardrailFailure::Http {
            status: error.status_code().as_u16(),
            detail: error.to_string(),
        }),
    }
});

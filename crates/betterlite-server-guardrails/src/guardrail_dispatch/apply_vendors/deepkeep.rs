use betterlite_config::sections::deepkeep_firewall::resolve::required_value;
use betterlite_config::sections::deepkeep_firewall::{
    Configured, UnreachableFallback, normalize_endpoint,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback as ArgsFallback;
use betterlite_guardrails::deepkeep::error::DeepKeepError;
use betterlite_guardrails::deepkeep::{DeepKeepGuardrail, InputType, Inputs, RequestContext};
use betterlite_guardrails::generic_guardrail_api::contract::call_and_trace_ids;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::third_party_init_a::deepkeep::DeepKeepArgs;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
use std::time::Duration;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

const PREFIX: &str = "guardrails.0.litellm_params";
const LITELLM_VERSION: &str = "1.105.1";
// the deepkeep_firewall section reads an unset timeout as 600 seconds
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) fn build(
    ports: &ClassPorts,
    args: &DeepKeepArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    // LiteLLM raises DeepKeepGuardrailMissingSecrets, a plain Exception, for each missing value
    let secret = |configured: Option<String>, variable: &str, path_name: &str| {
        required_value(configured, variable, PREFIX, path_name, &environment)
            .map_err(ApplyVendorError::DeepKeepSecrets)
    };
    let api_key = args
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    Ok(LiveGuardrail::Vendor(Box::new(DeepKeepHook {
        guard: DeepKeepGuardrail {
            settings: Configured {
                guardrail_name: args.name.clone(),
                api_key: SecretString::from(secret(api_key, "DEEPKEEP_API_KEY", "api_key")?),
                api_base: normalize_endpoint(&secret(
                    args.api_base.clone(),
                    "DEEPKEEP_API_BASE",
                    "api_base",
                )?),
                deepkeep_firewall_id: secret(
                    args.firewall_id.clone(),
                    "DEEPKEEP_FIREWALL_ID",
                    "deepkeep_firewall_id",
                )?,
                unreachable_fallback: match args.unreachable_fallback {
                    ArgsFallback::FailClosed => UnreachableFallback::FailClosed,
                    ArgsFallback::FailOpen => UnreachableFallback::FailOpen,
                },
                timeout: request_timeout(args.timeout)?,
            },
            client: ports.client.client.clone(),
        },
        base: base.clone(),
    })))
}

pub(super) fn request_timeout(seconds: Option<f64>) -> Result<Duration, ApplyVendorError> {
    let Some(configured) = seconds else {
        return Ok(DEFAULT_TIMEOUT);
    };
    Duration::try_from_secs_f64(configured).map_err(|source| ApplyVendorError::InvalidTimeout {
        path: format!("{PREFIX}.timeout"),
        source,
    })
}

vendor_hook!(DeepKeepHook { guard: DeepKeepGuardrail, base: GuardrailBase }; "DeepKeepGuardrail";
(hook, inputs, data, input_type, log) {
    let body = match data.get("body") {
        Some(GuardrailValue::Object(fields)) => fields.clone(),
        _ => Object::new(),
    };
    let dynamic_params = hook.base.dynamic_request_body_params(&body)?;
    let request_inputs = Inputs {
        texts: inputs.texts.clone().unwrap_or_default(),
        images: inputs.images.as_ref().map(|images| {
            images
                .iter()
                .map(|image| GuardrailValue::Text(image.clone()))
                .collect()
        }),
        tools: inputs
            .tools
            .as_deref()
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        let serialized = serde_json::to_vec(row)
                            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
                        serde_json::from_slice(&serialized)
                            .map_err(|error| GuardrailFailure::Other(error.to_string()))
                    })
                    .collect::<Result<Vec<_>, GuardrailFailure>>()
            })
            .transpose()?,
        tool_calls: inputs.tool_calls.clone(),
        structured_messages: inputs
            .structured_messages
            .as_deref()
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        let serialized = serde_json::to_vec(row)
                            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
                        serde_json::from_slice(&serialized)
                            .map_err(|error| GuardrailFailure::Other(error.to_string()))
                    })
                    .collect::<Result<Vec<_>, GuardrailFailure>>()
            })
            .transpose()?,
        model: inputs.model.clone(),
    };
    let (litellm_call_id, litellm_trace_id) = call_and_trace_ids(log.as_deref());
    let context = RequestContext {
        request_data: (*data).clone(),
        input_type: match input_type {
            GuardrailInputType::Request => InputType::Request,
            GuardrailInputType::Response => InputType::Response,
        },
        litellm_call_id,
        litellm_trace_id,
        litellm_version: LITELLM_VERSION.to_owned(),
        dynamic_params,
    };
    match hook.guard.apply(request_inputs, context).await {
        Ok(processed) => Ok(GuardrailApiInputs {
            texts: Some(processed.texts),
            images: processed
                .images
                .as_deref()
                .map(|rows| {
                    rows.iter()
                        .map(|value| {
                            let serialized = serde_json::to_vec(value)
                                .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
                            serde_json::from_slice(&serialized)
                                .map_err(|error| GuardrailFailure::Other(error.to_string()))
                        })
                        .collect::<Result<Vec<_>, GuardrailFailure>>()
                })
                .transpose()?,
            tools: processed
                .tools
                .as_deref()
                .map(|rows| {
                    rows.iter()
                        .map(|value| {
                            let serialized = serde_json::to_vec(value)
                                .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
                            serde_json::from_slice(&serialized)
                                .map_err(|error| GuardrailFailure::Other(error.to_string()))
                        })
                        .collect::<Result<Vec<_>, GuardrailFailure>>()
                })
                .transpose()?,
            tool_calls: processed.tool_calls,
            structured_messages: processed
                .structured_messages
                .as_deref()
                .map(|rows| {
                    rows.iter()
                        .map(|value| {
                            let serialized = serde_json::to_vec(value)
                                .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
                            serde_json::from_slice(&serialized)
                                .map_err(|error| GuardrailFailure::Other(error.to_string()))
                        })
                        .collect::<Result<Vec<_>, GuardrailFailure>>()
                })
                .transpose()?,
            model: None,
            stream_holdback_chars: None,
        }),
        Err(DeepKeepError::Blocked { reason }) => Err(GuardrailFailure::GuardrailRaised {
            guardrail_name: Some("deepkeep".to_owned()),
            message: reason,
            wrap_default_message: false,
            status_code: 400,
            blocked_content: true,
        }),
        Err(error) => Err(GuardrailFailure::Http {
            status: 500,
            detail: format!("DeepKeep guardrail API failed: {error}"),
        }),
    }
});

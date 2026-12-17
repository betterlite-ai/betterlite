use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup as _;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback as ArgsFallback;
use betterlite_guardrails::generic_guardrail_api::contract::{
    GenericApiBuildError, GenericApiGuardrail,
};
use betterlite_guardrails::generic_guardrail_api::{DEFAULT_TIMEOUT, GenericGuardrailAPI};
use betterlite_guardrails::generic_guardrail_contracts::{
    GenericGuardrailAPISettings, GuardrailOptions, UnreachableFallback,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::qohash::GUARDRAIL_PATH;
use betterlite_guardrails::third_party_init_a::generic_api::GenericApiArgs;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;
use super::contract_live;

const API_BASE_VARIABLE: &str = "GENERIC_GUARDRAIL_API_BASE";

pub(super) fn build(
    ports: &ClassPorts,
    args: &GenericApiArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let api_base = args
        .api_base
        .clone()
        .filter(|base| !base.is_empty())
        .or_else(|| {
            environment
                .lookup(API_BASE_VARIABLE)
                .filter(|base| !base.is_empty())
        })
        .ok_or(GenericApiBuildError::MissingApiBase)?;
    let trimmed_base = api_base.trim_end_matches('/');
    let normalized_base = if trimmed_base.ends_with(GUARDRAIL_PATH) {
        trimmed_base.to_owned()
    } else {
        format!("{trimmed_base}{GUARDRAIL_PATH}")
    };
    if args.streaming_sampling_rate == Some(0) {
        return Err(ApplyVendorError::from(
            GenericApiBuildError::InvalidSamplingRate,
        ));
    }
    let timeout = match args.timeout {
        Some(seconds) => Duration::try_from_secs_f64(seconds)
            .map_err(GenericApiBuildError::UnrepresentableTimeout)?,
        None => DEFAULT_TIMEOUT,
    };
    let settings = GenericGuardrailAPISettings::from_optional(Some(GuardrailOptions {
        provider_params: None,
        unreachable_fallback: Some(match args.unreachable_fallback {
            ArgsFallback::FailClosed => UnreachableFallback::FailClosed,
            ArgsFallback::FailOpen => UnreachableFallback::FailOpen,
        }),
        fail_on_error: Some(args.fail_on_error),
        streaming_end_of_stream_only: args.streaming_end_of_stream_only,
        streaming_sampling_rate: args.streaming_sampling_rate,
        streaming_transform_mode: args.streaming_transform_mode,
    }));
    let guard = GenericApiGuardrail {
        generic: GenericGuardrailAPI {
            api_key: args.api_key.clone(),
            api_base: normalized_base,
            headers: args.headers.clone().unwrap_or_default(),
            settings,
            provider_params: args.provider_specific_params.0.clone(),
            client: ports.client.client.clone(),
            timeout,
        },
        extra_headers: args.extra_headers.clone().unwrap_or_default(),
    };
    Ok(contract_live(guard, "GenericGuardrailAPI"))
}

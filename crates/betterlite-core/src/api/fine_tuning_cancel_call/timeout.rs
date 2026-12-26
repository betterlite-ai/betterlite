use betterlite_openai::batches::sdk::TimeoutPhases;

use super::{FineTuningCancelCall, OptionalTimeout};
use crate::api::resource_sdk_settings::timeout::{
    FineTuningTimeout, StructuredTimeout, TimeoutError, TimeoutValue, request_timeout,
    resolve_fine_tuning_timeout,
};

// optional_params.timeout or request_timeout or 600, and only openai, azure and bedrock keep the phases
pub(super) fn resolve_timeout(
    call: &FineTuningCancelCall,
    provider: Option<&str>,
) -> Result<FineTuningTimeout, TimeoutError> {
    let provider_name = provider.unwrap_or_default();
    match call.params.timeout.as_ref() {
        Some(OptionalTimeout::Phases(phases)) => {
            resolve_fine_tuning_timeout(None, provider_name, Some(structured_timeout(phases)))
        }
        Some(OptionalTimeout::Seconds(seconds)) if *seconds != 0.0_f64 => {
            resolve_fine_tuning_timeout(Some(&TimeoutValue::Number(*seconds)), provider_name, None)
        }
        Some(OptionalTimeout::Text(text)) if !text.is_empty() => resolve_fine_tuning_timeout(
            Some(&TimeoutValue::String(text.clone())),
            provider_name,
            None,
        ),
        None | Some(OptionalTimeout::Seconds(_) | OptionalTimeout::Text(_)) => Ok(
            FineTuningTimeout::Seconds(request_timeout(None, call.params.request_timeout)?),
        ),
    }
}

const fn structured_timeout(phases: &TimeoutPhases) -> StructuredTimeout {
    StructuredTimeout {
        connect: phases.connect,
        read: phases.read,
        write: phases.write,
        pool: phases.pool,
    }
}

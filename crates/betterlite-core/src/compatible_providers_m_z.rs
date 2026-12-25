use betterlite_context::non_default_params::Params;
use betterlite_models::decisions::Json as CallJson;
use betterlite_openai::sail_common::SailSettings;
use betterlite_openai::sail_common::error::SailError;
use betterlite_openai::sail_common::extra_body_for_sail;
// ast-grep-ignore: no-long-names
use betterlite_openai::sail_common::responses::responses_params_with_completion_window as window_params;
use betterlite_prompts::arguments::json::Object;
use serde::de::DeserializeOwned;

use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create_http::config::CreateParams;
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::vector_store_http_write::error::{BaseLlmException, HeaderMap};

mod tests;

// SailResponsesAPIConfig wraps the JSON provider config, so only these three steps differ from the generic Responses path
pub(crate) fn map_sail_params(
    params: &Params,
    model: &str,
    drop_params: bool,
) -> Result<Params, ResponsesParametersError> {
    let object: Object = convert(params)?;
    let mapped = window_params(&object, model, drop_params, &SailSettings::default())
        .map_err(|error| unsupported(&error, model))?;
    convert(&mapped)
}

pub(crate) fn without_service_tier(mut data: Object) -> Object {
    data.shift_remove("service_tier");
    data
}

pub(crate) fn sail_extra_body(
    extra_body: &Object,
    request: &Object,
    model: &str,
    params: &CreateParams,
) -> Result<Object, ConfigFailure> {
    let drop_params = matches!(params.extra.get("drop_params"), Some(CallJson::Bool(true)));
    extra_body_for_sail(
        extra_body,
        request.get("metadata"),
        model,
        drop_params,
        &SailSettings::default(),
    )
    .map_err(|error| sail_failure(&error))
}

fn unsupported(error: &SailError, model: &str) -> ResponsesParametersError {
    ResponsesParametersError::UnsupportedParams {
        provider: String::from("sail"),
        model: model.to_owned(),
        params: String::from(unsupported_param(error)),
    }
}

const fn unsupported_param(error: &SailError) -> &'static str {
    match error {
        SailError::UnsupportedServiceTier { .. }
        | SailError::ExtraBodyServiceTier { .. }
        | SailError::ConflictingWindows { .. } => "service_tier",
        SailError::CallerWindowInMetadata { .. } | SailError::UnsupportedCallerWindow { .. } => {
            "metadata.completion_window"
        }
    }
}

// the handler raises UnsupportedParamsError with 400; this path keeps the status and documents the class gap
fn sail_failure(error: &SailError) -> ConfigFailure {
    ConfigFailure::new(BaseLlmException {
        status_code: error.status_code(),
        message: error.to_string(),
        headers: HeaderMap::new(),
        status_code_is_synthesized: false,
    })
}

fn convert<Source, Target>(value: &Source) -> Result<Target, ResponsesParametersError>
where
    Source: serde::Serialize + ?Sized,
    Target: DeserializeOwned,
{
    let text =
        serde_json::to_string(value).map_err(|source| ResponsesParametersError::Json { source })?;
    serde_json::from_str(&text).map_err(|source| ResponsesParametersError::Json { source })
}

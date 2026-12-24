use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use serde_json::{Map, Value};
use thiserror::Error;

mod tests;

const RESPONSE_FORMAT: &str = "response_format";

pub const SUPPORTED_PARAMS: [&str; 4] = ["prompt", "response_format", "temperature", "language"];
pub const SUPPORTED_RESPONSE_FORMATS: [&str; 3] = ["json", "verbose_json", "text"];

#[derive(Debug, Error)]
pub enum GroqSttError {
    #[error(
        "Groq doesn't support response_format={value}. To drop unsupported openai params from the call, set `litellm.drop_params = True`"
    )]
    UnsupportedResponseFormat { value: String },
}

impl GroqSttError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::UnsupportedResponseFormat { .. } => 400,
        }
    }
}

pub struct MapParams<'request> {
    pub non_default: &'request Map<String, Value>,
    pub optional_params: &'request Map<String, Value>,
    pub drop_params: bool,
    pub global_drop_params: bool,
}

pub fn map_openai_params_stt(request: &MapParams<'_>) -> Result<Map<String, Value>, GroqSttError> {
    let mut optional_params = request.optional_params.clone();
    for (name, value) in request.non_default {
        if name != RESPONSE_FORMAT {
            optional_params.insert(name.clone(), value.clone());
            continue;
        }
        let supported = value
            .as_str()
            .is_some_and(|format| SUPPORTED_RESPONSE_FORMATS.contains(&format));
        if !(supported || request.global_drop_params || request.drop_params) {
            return Err(GroqSttError::UnsupportedResponseFormat {
                value: rendered(value),
            });
        }
        if supported {
            optional_params.insert(name.clone(), value.clone());
        }
    }
    Ok(optional_params)
}

fn rendered(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

// GroqSTTConfig as get_optional_params_transcription's hard-wired groq branch calls it, with litellm.drop_params from the settings
#[derive(Debug, Clone, Copy)]
pub struct GroqSttMapper {
    pub global_drop_params: bool,
}

impl OptionalParamsMapper for GroqSttMapper {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        drop_params: bool,
    ) -> Result<Params, MapperError> {
        let mapped = map_openai_params_stt(&MapParams {
            non_default: &wire_object(non_default_params)?,
            optional_params: &wire_object(&optional_params)?,
            drop_params,
            global_drop_params: self.global_drop_params,
        })
        .map_err(|error| MapperError {
            status_code: error.status_code(),
            message: error.to_string(),
        })?;
        serde_json::from_value(Value::Object(mapped)).map_err(|source| MapperError {
            status_code: 500,
            message: format!("the mapped groq transcription params are not params: {source}"),
        })
    }
}

fn wire_object(params: &Params) -> Result<Map<String, Value>, MapperError> {
    serde_json::to_value(params)
        .and_then(serde_json::from_value)
        .map_err(|source| MapperError {
            status_code: 500,
            message: format!("the groq transcription params are not a JSON object: {source}"),
        })
}

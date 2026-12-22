use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::credential_sources::getters::VertexParams;
use crate::studio_interactions::request::InteractionOptions;
use crate::token_cache::access_token_source::configured_credentials;

use super::error::GoogleInteractionError;

#[derive(Debug)]
pub(super) struct InteractionParams {
    project: Option<String>,
    ai_project: Option<String>,
    location: Option<String>,
    ai_location: Option<String>,
    credentials: Option<ConfiguredCredentials>,
    ai_credentials: Option<ConfiguredCredentials>,
}

impl InteractionParams {
    pub(super) fn parse(params: &Params) -> Result<Self, GoogleInteractionError> {
        let project: Option<String> = optional_param(params, "vertex_project")?;
        let ai_project: Option<String> = optional_param(params, "vertex_ai_project")?;
        let location: Option<String> = optional_param(params, "vertex_location")?;
        let ai_location: Option<String> = optional_param(params, "vertex_ai_location")?;
        let credentials: Option<ConfiguredCredentials> =
            optional_param(params, "vertex_credentials")?;
        let ai_credentials: Option<ConfiguredCredentials> =
            optional_param(params, "vertex_ai_credentials")?;
        Ok(Self {
            project,
            ai_project,
            location,
            ai_location,
            credentials,
            ai_credentials,
        })
    }

    pub(super) fn vertex(&self) -> VertexParams<'_> {
        VertexParams {
            project: self.project.as_deref(),
            ai_project: self.ai_project.as_deref(),
            location: self.location.as_deref(),
            ai_location: self.ai_location.as_deref(),
            credentials: self.credentials.as_ref(),
            ai_credentials: self.ai_credentials.as_ref(),
        }
    }
}

pub(super) fn interaction_options(
    params: &Params,
) -> Result<InteractionOptions, GoogleInteractionError> {
    Ok(InteractionOptions {
        tools: json_param(params, "tools"),
        system_instruction: json_param(params, "system_instruction"),
        stream: optional_param::<bool>(params, "stream")?,
        store: optional_param::<bool>(params, "store")?,
        background: optional_param::<bool>(params, "background")?,
        environment: json_param(params, "environment"),
        response_modalities: modalities(params)?,
        previous_interaction_id: optional_param::<String>(params, "previous_interaction_id")?,
        response_format: json_param(params, "response_format"),
        response_mime_type: optional_param::<String>(params, "response_mime_type")?,
        generation_config: generation_config(params)?,
    })
}

pub(super) fn decision_json(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::Text(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(decision_json).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, entry)| (name.clone(), decision_json(entry)))
                .collect(),
        ),
    }
}

trait ParameterValue: Sized {
    fn read(value: &JsonValue, field: &'static str) -> Result<Self, GoogleInteractionError>;
}

impl ParameterValue for String {
    fn read(value: &JsonValue, field: &'static str) -> Result<Self, GoogleInteractionError> {
        let JsonValue::Text(text) = value else {
            return Err(GoogleInteractionError::Params { field });
        };
        Ok(text.clone())
    }
}

impl ParameterValue for bool {
    fn read(value: &JsonValue, field: &'static str) -> Result<Self, GoogleInteractionError> {
        let JsonValue::Bool(flag) = value else {
            return Err(GoogleInteractionError::Params { field });
        };
        Ok(*flag)
    }
}

impl ParameterValue for ConfiguredCredentials {
    fn read(value: &JsonValue, field: &'static str) -> Result<Self, GoogleInteractionError> {
        let document = match value {
            JsonValue::Text(_) | JsonValue::Object(_) => decision_json(value),
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => {
                return Err(GoogleInteractionError::Params { field });
            }
        };
        configured_credentials(Some(&document))
            .map_err(|source| GoogleInteractionError::Credentials { field, source })?
            .ok_or(GoogleInteractionError::Params { field })
    }
}

fn optional_param<T>(
    params: &Params,
    field: &'static str,
) -> Result<Option<T>, GoogleInteractionError>
where
    T: ParameterValue,
{
    let Some(value) = params.get(field) else {
        return Ok(None);
    };
    if matches!(value, JsonValue::Null) {
        return Ok(None);
    }
    T::read(value, field).map(Some)
}

fn json_param(params: &Params, name: &str) -> Option<Json> {
    let value = params.get(name)?;
    if matches!(value, JsonValue::Null) {
        return None;
    }
    Some(decision_json(value))
}

fn modalities(params: &Params) -> Result<Option<Vec<String>>, GoogleInteractionError> {
    let Some(value) = params.get("response_modalities") else {
        return Ok(None);
    };
    let JsonValue::Array(items) = value else {
        if matches!(value, JsonValue::Null) {
            return Ok(None);
        }
        return Err(GoogleInteractionError::Params {
            field: "response_modalities",
        });
    };
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let JsonValue::Text(text) = item else {
            return Err(GoogleInteractionError::Params {
                field: "response_modalities",
            });
        };
        parsed.push(text.clone());
    }
    Ok(Some(parsed))
}

fn generation_config(
    params: &Params,
) -> Result<Option<IndexMap<String, Json>>, GoogleInteractionError> {
    let Some(value) = params.get("generation_config") else {
        return Ok(None);
    };
    match value {
        JsonValue::Null => Ok(None),
        JsonValue::Object(fields) => {
            let mut config = IndexMap::with_capacity(fields.len());
            for (name, entry) in fields {
                config.insert(name.clone(), decision_json(entry));
            }
            Ok(Some(config))
        }
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) | JsonValue::Array(_) => {
            Err(GoogleInteractionError::Params {
                field: "generation_config",
            })
        }
    }
}

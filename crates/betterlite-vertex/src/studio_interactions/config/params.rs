use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::credential_sources::getters::VertexParams;
use crate::studio_interactions::request::InteractionOptions;
use crate::token_cache::access_token_source::configured_credentials;

use super::error::GoogleInteractionError;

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
        Ok(Self {
            project: text_param(params, "vertex_project")?,
            ai_project: text_param(params, "vertex_ai_project")?,
            location: text_param(params, "vertex_location")?,
            ai_location: text_param(params, "vertex_ai_location")?,
            credentials: credentials_param(params, "vertex_credentials")?,
            ai_credentials: credentials_param(params, "vertex_ai_credentials")?,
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
        stream: bool_param(params, "stream")?,
        store: bool_param(params, "store")?,
        background: bool_param(params, "background")?,
        environment: json_param(params, "environment"),
        response_modalities: modalities(params)?,
        previous_interaction_id: text_param(params, "previous_interaction_id")?,
        response_format: json_param(params, "response_format"),
        response_mime_type: text_param(params, "response_mime_type")?,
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

fn text_param(
    params: &Params,
    field: &'static str,
) -> Result<Option<String>, GoogleInteractionError> {
    match params.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Text(value)) => Ok(Some(value.clone())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(GoogleInteractionError::Params { field }),
    }
}

fn bool_param(
    params: &Params,
    field: &'static str,
) -> Result<Option<bool>, GoogleInteractionError> {
    match params.get(field) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(value)) => Ok(Some(*value)),
        Some(
            JsonValue::Number(_) | JsonValue::Text(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(GoogleInteractionError::Params { field }),
    }
}

fn json_param(params: &Params, name: &str) -> Option<Json> {
    let value = params.get(name)?;
    if matches!(value, JsonValue::Null) {
        return None;
    }
    Some(decision_json(value))
}

fn credentials_param(
    params: &Params,
    field: &'static str,
) -> Result<Option<ConfiguredCredentials>, GoogleInteractionError> {
    let Some(value) = params.get(field) else {
        return Ok(None);
    };
    let document = match value {
        JsonValue::Null => return Ok(None),
        JsonValue::Text(_) | JsonValue::Object(_) => decision_json(value),
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) => {
            return Err(GoogleInteractionError::Params { field });
        }
    };
    configured_credentials(Some(&document))
        .map_err(|_error| GoogleInteractionError::Params { field })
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

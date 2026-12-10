use betterlite_models::call_helpers::generic_params::{
    GenericParamsError, normalize_generic_params,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::Deserialize;

use crate::model_team_assignment::types::UpdateDeployment;
use crate::model_write_fields::fields::ModelPatch;

const STRING_MESSAGE: &str = "Input should be a valid string";

// updateDeployment as pydantic builds it: the two blobs carry ModelInfo's id/defaults and GenericLiteLLMParams'
// false defaults, while every explicit null stays for update_db_model's clear loops.
#[derive(Debug)]
pub struct PatchRequest {
    pub patch: UpdateDeployment,
    pub fields: Option<ModelPatch>,
}

#[derive(Debug, Deserialize)]
struct FieldsPayload {
    #[serde(default)]
    litellm_params: Option<ModelPatch>,
}

pub fn decode(body: &[u8]) -> Result<PatchRequest, BodyError> {
    let raw = decode_body::<UpdateDeployment>(body)?;
    let fields = decode_body::<FieldsPayload>(body)?.litellm_params;
    Ok(PatchRequest {
        patch: normalize(raw)?,
        fields,
    })
}

pub fn normalize(mut patch: UpdateDeployment) -> Result<UpdateDeployment, BodyError> {
    if let Some(params) = patch.litellm_params.take() {
        patch.litellm_params = Some(normalized_params(&params)?);
    }
    if let Some(info) = patch.model_info.take() {
        patch.model_info = Some(model_info(info)?);
    }
    Ok(patch)
}

// updateLiteLLMParams(**raw).model_dump(exclude_none=True), then the nulls the clear loops read put back.
fn normalized_params(raw: &JsonObject) -> Result<JsonObject, BodyError> {
    let mut params = normalize_generic_params(raw).map_err(|error| match error {
        GenericParamsError::MaxRetries { value, .. } => BodyError::value_error(
            &["body", "litellm_params"],
            format!("Value error, invalid literal for int() with base 10: '{value}'"),
        ),
        GenericParamsError::Affinity(reason) => BodyError::value_error(
            &["body", "litellm_params", "provider_affinity_header"],
            format!("Value error, {reason}"),
        ),
    })?;
    for (field, value) in raw {
        if matches!(value, Json::Null) {
            params.insert(field.clone(), Json::Null);
        }
    }
    Ok(params)
}

// ModelInfo.__init__: an id is always present and both flags default to false; the extra fields stay as sent.
fn model_info(mut info: JsonObject) -> Result<JsonObject, BodyError> {
    let id = match info.get("id") {
        None | Some(Json::Null) => Json::Text(uuid::Uuid::new_v4().to_string()),
        Some(Json::Number(number)) if number.is_i64() || number.is_u64() => {
            Json::Text(number.to_string())
        }
        Some(Json::Text(text)) => Json::Text(text.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(invalid_id());
        }
    };
    info.insert("id".to_owned(), id);
    for flag in ["db_model", "member_auto_router"] {
        info.entry(flag.to_owned()).or_insert(Json::Bool(false));
    }
    Ok(info)
}

fn invalid_id() -> BodyError {
    BodyError::value_error(&["body", "model_info", "id"], STRING_MESSAGE.to_owned())
}

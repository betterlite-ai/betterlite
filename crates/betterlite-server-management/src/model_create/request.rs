use betterlite_models::call_helpers::generic_params::{
    GenericParamsError, normalize_generic_params,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::Deserialize;
use serde::de::Error as _;

use crate::model_write_fields::fields::ModelPatch;

// add_new_model's Deployment body; the shared decoder turns serde's issues into FastAPI's 422 shape and a missing model_info becomes an empty ModelInfo.
#[derive(Deserialize)]
struct ModelRequestPayload {
    model_name: String,
    #[serde(deserialize_with = "params_with_model")]
    litellm_params: JsonObject,
    #[serde(default)]
    model_info: Option<JsonObject>,
}

// The litellm_params keys the credential and session-tag checks read, decoded by ModelPatch's own serde contract.
#[derive(Deserialize)]
struct WriteFieldsPayload {
    litellm_params: ModelPatch,
}

// add_new_model's built deployment and the two writes the credential checks judge.
#[derive(Debug)]
pub struct CreateModelRequest {
    pub deployment: DeploymentSpec,
    pub fields: ModelPatch,
}

pub fn decode(body: &[u8]) -> Result<CreateModelRequest, BodyError> {
    let payload = decode_body::<ModelRequestPayload>(body)?;
    let fields = decode_body::<WriteFieldsPayload>(body)?.litellm_params;
    build(payload, fields)
}

// ast-grep-ignore: no-custom-serde
fn params_with_model<'de, D>(deserializer: D) -> Result<JsonObject, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let params = JsonObject::deserialize(deserializer)?;
    match params.get("model") {
        Some(Json::Text(_)) => Ok(params),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(D::Error::custom("Input should be a valid string"))
        }
        None => Err(D::Error::missing_field("model")),
    }
}

fn build(
    payload: ModelRequestPayload,
    fields: ModelPatch,
) -> Result<CreateModelRequest, BodyError> {
    let params =
        normalize_generic_params(&payload.litellm_params).map_err(|error| match error {
            GenericParamsError::MaxRetries { value, .. } => BodyError::value_error(
                &["body", "litellm_params"],
                format!("Value error, invalid literal for int() with base 10: '{value}'"),
            ),
            GenericParamsError::Affinity(error) => BodyError::value_error(
                &["body", "litellm_params", "provider_affinity_header"],
                format!("Value error, {error}"),
            ),
        })?;
    let deployment = DeploymentSpec::new(
        payload.model_name,
        params,
        payload.model_info.unwrap_or_default(),
        JsonObject::new(),
        || uuid::Uuid::new_v4().to_string(),
    )
    .map_err(|error| match error {
        InvalidDeployment::ModelInfoId => BodyError::value_error(
            &["body", "model_info", "id"],
            "Input should be a valid string".to_owned(),
        ),
        other => BodyError::value_error(&["body"], format!("Value error, {other}")),
    })?;
    Ok(CreateModelRequest { deployment, fields })
}

use betterlite_bedrock::aws_settings::AwsSessionTag;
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

// add_new_model's built deployment and the two writes the credential checks judge.
#[derive(Debug)]
pub struct CreateModelRequest {
    pub deployment: DeploymentSpec,
    pub fields: ModelPatch,
}

pub fn decode(body: &[u8]) -> Result<CreateModelRequest, BodyError> {
    let payload = decode_body::<ModelRequestPayload>(body)?;
    build(payload)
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

fn build(payload: ModelRequestPayload) -> Result<CreateModelRequest, BodyError> {
    let fields = ModelPatch {
        litellm_credential_name: credential(&payload.litellm_params)?,
        aws_session_tags: session_tags(&payload.litellm_params)?,
    };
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

// an absent name leaves it alone, an explicit null is Some(None), a string is Some(Some(name))
#[cfg_attr(test, mutants::skip)]
fn credential(params: &JsonObject) -> Result<Option<Option<String>>, BodyError> {
    match params.get("litellm_credential_name") {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(None)),
        Some(Json::Text(name)) => Ok(Some(Some(name.clone()))),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(BodyError::value_error(
                &["body", "litellm_params", "litellm_credential_name"],
                "Input should be a valid string".to_owned(),
            ))
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn session_tags(params: &JsonObject) -> Result<Option<Vec<AwsSessionTag>>, BodyError> {
    let Some(value) = params.get("aws_session_tags") else {
        return Ok(None);
    };
    match value {
        Json::Null => Ok(None),
        Json::List(items) => {
            let mut tags = Vec::with_capacity(items.len());
            for item in items {
                tags.push(session_tag(item)?);
            }
            Ok(Some(tags))
        }
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
            Err(BodyError::value_error(
                &["body", "litellm_params", "aws_session_tags"],
                "Input should be a valid list".to_owned(),
            ))
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn session_tag(item: &Json) -> Result<AwsSessionTag, BodyError> {
    let Json::Object(tag) = item else {
        return Err(BodyError::value_error(
            &["body", "litellm_params", "aws_session_tags"],
            "Input should be a valid dictionary or instance of AwsSessionTag".to_owned(),
        ));
    };
    match (tag.get("Key"), tag.get("Value")) {
        (Some(Json::Text(key)), Some(Json::Text(value))) => Ok(AwsSessionTag {
            key: key.clone(),
            value: value.clone(),
        }),
        _ => Err(BodyError::value_error(
            &["body", "litellm_params", "aws_session_tags"],
            "Input should be a valid string".to_owned(),
        )),
    }
}

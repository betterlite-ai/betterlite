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

// add_new_model's Deployment body: the shared decoder turns serde's issues into FastAPI's 422 shape.
// Deployment.__init__ defaults model_info to an empty ModelInfo, so the body may leave it out.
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
    build(decode_body::<ModelRequestPayload>(body)?)
}

// LiteLLM_Params requires model; the rest of the params stay untyped so every key is stored as sent.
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
    let params = normalize_generic_params(&payload.litellm_params).map_err(normalize_issue)?;
    let deployment = DeploymentSpec::new(
        payload.model_name,
        params,
        payload.model_info.unwrap_or_default(),
        JsonObject::new(),
        generated_id,
    )
    .map_err(spec_issue)?;
    Ok(CreateModelRequest { deployment, fields })
}

// ModelInfo.__init__ generates the id Deployment.__init__ leaves absent.
fn generated_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

// an absent name leaves it alone, an explicit null is Some(None), a string is Some(Some(name))
fn credential(params: &JsonObject) -> Result<Option<Option<String>>, BodyError> {
    match params.get("litellm_credential_name") {
        None => Ok(None),
        Some(Json::Null) => Ok(Some(None)),
        Some(Json::Text(name)) => Ok(Some(Some(name.clone()))),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => Err(
            field_issue("litellm_credential_name", "Input should be a valid string"),
        ),
    }
}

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
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => Err(field_issue(
            "aws_session_tags",
            "Input should be a valid list",
        )),
    }
}

fn session_tag(item: &Json) -> Result<AwsSessionTag, BodyError> {
    let Json::Object(tag) = item else {
        return Err(field_issue(
            "aws_session_tags",
            "Input should be a valid dictionary or instance of AwsSessionTag",
        ));
    };
    match (tag.get("Key"), tag.get("Value")) {
        (Some(Json::Text(key)), Some(Json::Text(value))) => Ok(AwsSessionTag {
            key: key.clone(),
            value: value.clone(),
        }),
        _ => Err(field_issue(
            "aws_session_tags",
            "Input should be a valid string",
        )),
    }
}

fn normalize_issue(error: GenericParamsError) -> BodyError {
    match error {
        GenericParamsError::MaxRetries { value, .. } => BodyError::value_error(
            &["body", "litellm_params"],
            format!("Value error, invalid literal for int() with base 10: '{value}'"),
        ),
        GenericParamsError::Affinity(error) => BodyError::value_error(
            &["body", "litellm_params", "provider_affinity_header"],
            format!("Value error, {error}"),
        ),
    }
}

fn spec_issue(error: InvalidDeployment) -> BodyError {
    match error {
        InvalidDeployment::ModelInfoId => BodyError::value_error(
            &["body", "model_info", "id"],
            "Input should be a valid string".to_owned(),
        ),
        other => BodyError::value_error(&["body"], format!("Value error, {other}")),
    }
}

fn field_issue(field: &str, message: &str) -> BodyError {
    BodyError::value_error(&["body", "litellm_params", field], message.to_owned())
}

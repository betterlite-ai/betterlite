use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::call_wrapper::error::plain_error;
use crate::router_batch_create::argument;
use crate::router_call_contract::GenericOutcome;
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::Deployment;

const HIDDEN_PARAMS: &str = "_hidden_params";
const MAPPING: &str = "model_file_id_mapping";
const NOT_A_FILE: &str = "the acreate_file answer is not a file object with an id";

// add_model_file_id_mappings: each deployment's model_info.id to the id of the file its upload answered.
pub(super) fn file_id_mapping(
    deployments: &[Deployment],
    answers: &[GenericOutcome],
) -> Result<Json, GenericError> {
    let mut mapping = JsonObject::new();
    for (deployment, answer) in deployments.iter().zip(answers) {
        let model_id = match deployment.model_info.get("id") {
            None | Some(Json::Null) => continue,
            Some(Json::Text(id)) => id.clone(),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(argument("model_info.id", "a string"));
            }
        };
        let file_id = match answer {
            GenericOutcome::Json(Json::Object(fields)) => fields.get("id"),
            GenericOutcome::Json(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
            )
            | GenericOutcome::Bytes(_)
            | GenericOutcome::Stream(_)
            | GenericOutcome::Http(_) => None,
        };
        let id = file_id.ok_or_else(|| GenericError::from(plain_error(NOT_A_FILE)))?;
        mapping.insert(model_id, id.clone());
    }
    Ok(Json::Object(mapping))
}

// returned_response._hidden_params["model_file_id_mapping"] on the first deployment's answer; a null _hidden_params reads as empty.
pub(super) fn with_mapping(
    first: GenericOutcome,
    mapping: Json,
) -> Result<GenericOutcome, GenericError> {
    let GenericOutcome::Json(Json::Object(mut fields)) = first else {
        return Err(GenericError::from(plain_error(NOT_A_FILE)));
    };
    let hidden = fields.entry(HIDDEN_PARAMS.to_owned()).or_insert(Json::Null);
    if matches!(hidden, Json::Null) {
        *hidden = Json::Object(JsonObject::new());
    }
    let Json::Object(params) = hidden else {
        return Err(argument(HIDDEN_PARAMS, "an object"));
    };
    params.insert(MAPPING.to_owned(), mapping);
    Ok(GenericOutcome::Json(Json::Object(fields)))
}

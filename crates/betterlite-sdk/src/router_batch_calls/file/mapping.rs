use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::call_wrapper::error::plain_error;
use crate::router_batch_create::argument;
use crate::router_call_contract::GenericOutcome;
use crate::router_call_contract::error::GenericError;
use crate::router_completion::support::set_hidden_param;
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

// returned_response._hidden_params["model_file_id_mapping"] on the first deployment's answer.
pub(super) fn with_mapping(
    first: GenericOutcome,
    mapping: Json,
) -> Result<GenericOutcome, GenericError> {
    let GenericOutcome::Json(Json::Object(mut fields)) = first else {
        return Err(GenericError::from(plain_error(NOT_A_FILE)));
    };
    // set_hidden_param writes only into an object, so a null _hidden_params becomes {} here and any other value is refused
    match fields.get_mut(HIDDEN_PARAMS) {
        None | Some(Json::Object(_)) => {}
        Some(hidden @ Json::Null) => *hidden = Json::Object(JsonObject::new()),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(argument(HIDDEN_PARAMS, "an object"));
        }
    }
    let mut body = Json::Object(fields);
    set_hidden_param(&mut body, MAPPING, mapping);
    Ok(GenericOutcome::Json(body))
}

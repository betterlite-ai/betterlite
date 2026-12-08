use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_models::decisions::Json;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;
use serde::Serialize;

// FastAPI's 422 body for a body the request model rejects, as the budget routes answer one.
#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

fn unprocessable(message: String) -> Response {
    let body = ValidationBody { detail: message };
    (StatusCode::UNPROCESSABLE_ENTITY, AxumJson(body)).into_response()
}

pub(super) fn decode(body: &[u8]) -> Result<NewTeamRequest, Box<Response>> {
    let value: Json =
        serde_json::from_slice(body).map_err(|error| Box::new(unprocessable(error.to_string())))?;
    NewTeamRequest::from_value(&value).map_err(|error| Box::new(unprocessable(error.to_string())))
}

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::api::file_read_route::ports::FileReadFailure;

pub(in crate::api::file_read_route) fn credentials_provider(
    credentials: &JsonObject,
) -> Result<String, FileReadFailure> {
    match credentials.get("custom_llm_provider") {
        Some(Json::Text(name)) => Ok(name.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => Err(FileReadFailure::Raised(String::from(
            "'custom_llm_provider'",
        ))),
    }
}

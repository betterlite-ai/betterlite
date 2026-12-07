use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_server_management::model_effective_fields as shared;

pub mod credential;

pub mod effective {
    use betterlite_db::stored_cipher::DbCipher;
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_server_management::model_effective_fields::effective as shared;

    // the model a write leaves on the row, decrypting the stored one only when the patch omits it
    #[must_use]
    pub fn effective_model(
        cipher: &DbCipher,
        incoming: Option<&JsonObject>,
        existing: Option<&JsonObject>,
    ) -> Option<String> {
        shared::effective_model(cipher, incoming, existing)
    }

    #[must_use]
    pub fn effective_complexity_config(
        incoming: Option<&JsonObject>,
        existing: Option<&JsonObject>,
    ) -> Option<Json> {
        shared::effective_complexity_config(incoming, existing)
    }
}

pub mod error {
    use betterlite_server_management::model_effective_fields::error as shared;

    pub type ModelFieldError = shared::ModelFieldError;
    pub type Refusal = shared::Refusal;
}

pub mod ptu {
    use betterlite_models::model_registration::JsonObject;
    use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
    use betterlite_server_management::model_effective_fields::ptu as shared;

    use super::error::ModelFieldError;

    // empty while attribution is off, so disabling pauses PTU instead of erasing what an earlier opt-in stored
    #[must_use]
    pub async fn explicitly_cleared_ptu_fields(
        incoming: Option<&JsonObject>,
        attribution: &dyn PtuAttribution,
    ) -> Vec<&'static str> {
        shared::explicitly_cleared_ptu_fields(incoming, attribution).await
    }

    // the PTU invariant holds over the model_info the patch would store, not over the fields it happened to send
    #[must_use]
    pub async fn merged_ptu_model_info(
        stored: &JsonObject,
        incoming: Option<&JsonObject>,
        attribution: &dyn PtuAttribution,
    ) -> JsonObject {
        shared::merged_ptu_model_info(stored, incoming, attribution).await
    }

    // judged on the request's own model_info, so an unrelated patch of a model that still stores PTU terms passes
    pub async fn check_ptu_fields_allowed(
        incoming: &JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<(), ModelFieldError> {
        shared::check_ptu_fields_allowed(incoming, attribution).await
    }

    pub fn check_ptu_model_info(model_info: &JsonObject) -> Result<(), ModelFieldError> {
        shared::check_ptu_model_info(model_info)
    }
}

pub mod rate_limits;
pub mod stored;
pub mod strategy;
mod tests;

// decrypt_value_helper with exception_type="debug" and return_original_value=True: a value that does not open stays as stored
#[must_use]
pub fn decrypted_text(cipher: &DbCipher, stored: &str, field: &str) -> String {
    shared::decrypted_text(cipher, stored, field)
}

// LiteLLM's _decrypted_model: a stored model that is not text names no model
#[must_use]
pub fn decrypted_model(cipher: &DbCipher, stored_model: Option<&Json>) -> Option<String> {
    shared::decrypted_model(cipher, stored_model)
}

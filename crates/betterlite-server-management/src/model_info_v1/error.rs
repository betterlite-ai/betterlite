use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

// LiteLLM's 500 bodies for a proxy without a model list or router.
pub const MODEL_LIST_MISSING: &str = "LLM Model List not loaded in. Make sure you passed models in your config.yaml or on the LiteLLM Admin UI. - https://docs.litellm.ai/docs/proxy/configs";
pub const ROUTER_MISSING: &str = "LLM Router is not loaded in. Make sure you passed models in your config.yaml or on the LiteLLM Admin UI. - https://docs.litellm.ai/docs/proxy/configs";

// The status and the `detail` value the route writes; LiteLLM raises these as HTTPException.
#[derive(Debug, thiserror::Error)]
#[error("model info failed with status {}", status.as_u16())]
pub struct ModelInfoError {
    pub status: StatusCode,
    pub detail: Json,
}

impl ModelInfoError {
    #[must_use]
    pub fn error(status: StatusCode, message: &str) -> Self {
        let mut detail = JsonObject::new();
        detail.insert("error".to_owned(), Json::Text(message.to_owned()));
        Self {
            status,
            detail: Json::Object(detail),
        }
    }

    #[must_use]
    pub fn message(status: StatusCode, message: String) -> Self {
        Self {
            status,
            detail: Json::Text(message),
        }
    }

    #[must_use]
    pub fn model_list_missing() -> Self {
        Self::error(StatusCode::INTERNAL_SERVER_ERROR, MODEL_LIST_MISSING)
    }

    #[must_use]
    pub fn router_missing() -> Self {
        Self::error(StatusCode::INTERNAL_SERVER_ERROR, ROUTER_MISSING)
    }

    #[must_use]
    pub fn database_not_connected() -> Self {
        Self::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str(),
        )
    }

    #[must_use]
    pub fn model_not_found(model_id: &str) -> Self {
        Self::error(
            StatusCode::BAD_REQUEST,
            &format!("Model id = {model_id} not found on litellm proxy"),
        )
    }

    #[must_use]
    pub fn internal(message: &str) -> Self {
        Self::message(StatusCode::INTERNAL_SERVER_ERROR, message.to_owned())
    }
}

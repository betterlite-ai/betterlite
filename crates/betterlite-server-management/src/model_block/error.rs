use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::store::StoreError;

// CommonProxyErrors.db_not_connected_error.value, the detail of the HTTPException raised before every other gate
pub const DB_NOT_CONNECTED: &str = CommonProxyErrors::DbNotConnectedError.as_str();
pub const STORAGE_DISABLED: &str = "Model updates only supported for DB-stored models";
pub const ADMIN_REQUIRED: &str = "Only proxy admins can change a model's blocked flag.";
pub const CONFIG_MODEL: &str =
    "Cannot edit config-based model. Store model in DB via /model/new first.";

// The two exceptions _set_model_blocked_status lets out: the dict-detail HTTPException and a ProxyException.
#[derive(Debug)]
pub enum BlockFailure {
    DatabaseNotConnected,
    Proxy(Box<ProxyException>),
}

#[must_use]
pub fn proxy_failure(
    message: String,
    error_type: ProxyErrorTypes,
    status: i64,
    param: Option<String>,
) -> BlockFailure {
    BlockFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: error_type.to_string(),
        param,
        code: ExceptionCode::Status(status),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

// The catch-all at the end of _set_model_blocked_status: an exception that is neither HTTPException nor ProxyException
#[must_use]
pub fn update_failure(error: &StoreError) -> BlockFailure {
    proxy_failure(
        format!("Error updating model blocked status: {error}"),
        ProxyErrorTypes::InternalServerError,
        500,
        None,
    )
}

#[must_use]
pub fn unknown_model(model_id: &str) -> BlockFailure {
    proxy_failure(
        format!("Model {model_id} not found on proxy."),
        ProxyErrorTypes::NotFoundError,
        404,
        None,
    )
}

// WrittenModel.model_info: the updated row's model_info column as the row protocol returns it.
#[must_use]
pub fn row_model_info(row: &JsonObject) -> Json {
    row.get("model_info").cloned().unwrap_or(Json::Null)
}

use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_error::envelope::{DetailBody, ErrorObject, ErrorResponse, WireField};
use betterlite_server_base::management_rbac::FeatureAccessError;

use super::ports::{FeatureError, StoreError};

#[derive(Debug, thiserror::Error)]
pub enum AgentActivityError {
    #[error(transparent)]
    Feature(#[from] FeatureError),
    #[error(transparent)]
    Access(#[from] AgentAccessError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl IntoResponse for AgentActivityError {
    fn into_response(self) -> Response {
        match self {
            Self::Feature(FeatureAccessError::Disabled(feature)) => (
                StatusCode::FORBIDDEN,
                Json(DetailBody {
                    detail: feature.denial(),
                }),
            )
                .into_response(),
            Self::Feature(FeatureAccessError::Privileges(never)) => match never {},
            Self::Access(access) => {
                let status = StatusCode::from_u16(access.status())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let detail = access.to_string();
                (status, Json(DetailBody { detail })).into_response()
            }
            Self::Store(store) => unhandled_store(&store),
        }
    }
}

// Driver diagnostics can identify an outage, but never belong in the plain endpoint's response.
fn unhandled_store(store: &StoreError) -> Response {
    if let Some(chain) = outage_chain(store) {
        let unavailable = service_unavailable_error(&chain);
        let body = ErrorResponse {
            error: ErrorObject {
                message: unavailable.message,
                error_type: WireField::Text(unavailable.error_type.to_owned()),
                param: WireField::Text(unavailable.param.to_owned()),
                code: WireField::Text(unavailable.code.to_owned()),
            },
        };
        return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    }
    let error = BTreeMap::from([
        ("message", "Internal server error"),
        ("type", "internal_server_error"),
    ]);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(BTreeMap::from([("error", error)])),
    )
        .into_response()
}

fn outage_chain(store: &StoreError) -> Option<Chain> {
    let (error_type, message) = if is_native_transport_error(store) {
        (ErrorType::Connect, store.to_string())
    } else if let StoreError::SqlState { source, .. } = store {
        (
            ErrorType::RawQuery,
            source.driver.as_db_error()?.message().to_owned(),
        )
    } else {
        return None;
    };
    let chain = Chain::from_error(&DbError {
        error_type,
        message,
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    });
    chain.find_outage()?;
    Some(chain)
}

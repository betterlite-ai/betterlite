use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_core::api::claude_plugin_policy::{
    ClaudePluginPolicyError, PluginErrorDetail, PluginErrorFields,
};
use betterlite_db::auxiliary_repository::repository::TableError;
use serde::Serialize;
use thiserror::Error;

use crate::auth::auth_identity::StageFailure;
use crate::auth::failures::stage_failure_response;

// every handler failure becomes FastAPI's detail object or the auth envelope the key would have answered
#[derive(Debug, Error)]
pub(crate) enum ClaudePluginAccessError {
    #[error(transparent)]
    Policy(#[from] ClaudePluginPolicyError),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error("the presented key was rejected")]
    KeyRejected(Box<StageFailure>),
    #[error("the caller's plugin permissions are not readable")]
    KeyView {
        #[source]
        source: serde_json::Error,
    },
}

impl IntoResponse for ClaudePluginAccessError {
    fn into_response(self) -> Response {
        let fields = match self {
            Self::Policy(error) => error.fields(),
            Self::KeyRejected(failure) => return stage_failure_response(&failure),
            Self::Table(error) => {
                marketplace_failure(format!("Failed to generate marketplace: {error}"))
            }
            Self::KeyView { source } => marketplace_failure(format!(
                "Failed to generate marketplace: the caller's plugin permissions are not readable: {source}"
            )),
        };
        error_body(fields)
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: PluginErrorDetail,
}

const fn marketplace_failure(message: String) -> PluginErrorFields {
    PluginErrorFields {
        status_code: 500,
        detail: PluginErrorDetail { error: message },
    }
}

fn error_body(fields: PluginErrorFields) -> Response {
    let status =
        StatusCode::from_u16(fields.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(DetailBody {
            detail: fields.detail,
        }),
    )
        .into_response()
}

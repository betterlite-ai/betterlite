use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::finops::focus::{FocusUsageError, get_usage_data};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::finops::focus::engine::rows::UsageRowError;
use betterlite_logging::finops::focus::engine::summary::SummaryError;
use betterlite_logging::focus_records::transformer::TransformError;
use betterlite_models::vantage_endpoints::{
    VantageDryRunRequest, VantageExportRequest, VantageExportResponse,
};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use super::vantage::error::VantageExportError as LoggerError;
use super::vantage_routes::VantageRoutesState;
use super::vantage_routes::store::VantageStoreError;

mod body;
mod manual;
mod preview;
mod tests;

#[derive(Clone)]
pub struct ExportState {
    pub settings: VantageRoutesState,
    pub database: Option<Arc<PostgresStore>>,
    pub http: Arc<ProxiedClient>,
    pub environment: Arc<dyn EnvironmentLookup>,
}

#[derive(Clone, Copy, Debug)]
pub enum Operation {
    Preview,
    Export,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RequestBody {
    Preview(VantageDryRunRequest),
    Export(VantageExportRequest),
}

pub fn decode_vantage_export_body(
    operation: Operation,
    bytes: &[u8],
) -> Result<RequestBody, VantageExportError> {
    match operation {
        Operation::Preview => body::decode(bytes).map(RequestBody::Preview),
        Operation::Export => body::decode(bytes).map(RequestBody::Export),
    }
}

pub const PREVIEW_PATH: &str = "/vantage/dry-run";
pub const EXPORT_PATH: &str = "/vantage/export";

pub fn routes(state: ExportState) -> Router {
    Router::new()
        .route(
            PREVIEW_PATH,
            post(handle).layer(Extension(Operation::Preview)),
        )
        .route(
            EXPORT_PATH,
            post(handle).layer(Extension(Operation::Export)),
        )
        .with_state(state)
}

async fn handle(
    State(state): State<ExportState>,
    Extension(operation): Extension<Operation>,
    caller: Option<Extension<AuthContext>>,
    bytes: Bytes,
) -> Result<Json<VantageExportResponse>, VantageExportError> {
    let Extension(context) = caller.ok_or(VantageExportError::Unauthenticated)?;
    let request = decode_vantage_export_body(operation, &bytes)?;
    if !context.principal.roles.contains(&Role::PlatformAdmin) {
        return Err(VantageExportError::Forbidden);
    }
    let response = match request {
        RequestBody::Preview(input) => {
            let store = state
                .database
                .as_deref()
                .ok_or(VantageExportError::Database)?;
            let data = get_usage_data(store, input.limit, None, None).await?;
            preview::response(data)?
        }
        RequestBody::Export(input) => manual::export(&state, input).await?,
    };
    tracing::info!(?operation, "Vantage request completed");
    Ok(Json(response))
}

#[derive(Debug, thiserror::Error)]
pub enum VantageExportError {
    #[error("the caller is not authenticated")]
    Unauthenticated,
    #[error("only a proxy administrator can export usage")]
    Forbidden,
    #[error("the request body is required")]
    Missing,
    #[error("the request body must be an object")]
    Object,
    #[error("the request body is invalid")]
    Invalid(#[source] Box<serde_path_to_error::Error<serde_json::Error>>),
    #[error("the request is not valid JSON")]
    Syntax {
        position: usize,
        #[source]
        error: serde_json::Error,
    },
    #[error("the database is not connected")]
    Database,
    #[error("Vantage settings have not been initialized")]
    Unconfigured,
    #[error("Vantage settings could not be read")]
    Settings(#[from] VantageStoreError),
    #[error("Vantage usage could not be exported")]
    Delivery(#[from] LoggerError),
    #[error("usage could not be queried")]
    Query(#[from] FocusUsageError),
    #[error("usage could not be decoded")]
    Rows(#[from] UsageRowError),
    #[error("usage could not be normalized")]
    Transform(#[from] TransformError),
    #[error("usage could not be summarized")]
    Summary(#[from] SummaryError),
    #[error("the preview could not be encoded")]
    Projection(#[from] serde_json::Error),
}

#[derive(Serialize)]
struct Failure {
    detail: Detail,
}
#[derive(Serialize)]
struct Detail {
    error: String,
}

impl IntoResponse for VantageExportError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Unauthenticated => return unauthenticated(),
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Unconfigured => StatusCode::NOT_FOUND,
            Self::Missing => return body::validation("missing", None),
            Self::Object => return body::validation("model_attributes_type", None),
            Self::Syntax { position, .. } => return body::invalid_json(*position),
            Self::Invalid(source) => return body::invalid(source),
            Self::Database
            | Self::Settings(_)
            | Self::Delivery(_)
            | Self::Query(_)
            | Self::Rows(_)
            | Self::Transform(_)
            | Self::Summary(_)
            | Self::Projection(_) => {
                tracing::error!(error=%self,"Vantage request failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let detail = Detail {
            error: self.to_string(),
        };
        (status, Json(Failure { detail })).into_response()
    }
}

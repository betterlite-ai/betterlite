use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use betterlite_models::cloudzero_endpoints::{CloudZeroExportRequest, CloudZeroExportResponse};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::decode_body;

use super::auth::{caller_principal, require_proxy_admin};
use super::backend::CloudZeroRunError;
use super::error::CloudZeroRoutesError;
use super::response::dry_run_response;
use super::state::CloudZeroRoutesState;

pub(crate) async fn dry_run_export(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<CloudZeroExportResponse>, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroExportRequest =
        decode_body(&body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    let Some(backend) = state.backend.as_deref() else {
        return Err(CloudZeroRoutesError::failed(
            "perform CloudZero dry run export",
            CloudZeroRunError::DatabaseMissing,
        ));
    };
    let export = backend
        .dry_run(request.limit)
        .await
        .map_err(|error| CloudZeroRoutesError::failed("perform CloudZero dry run export", error))?;
    let response = dry_run_response(&export)
        .map_err(|error| CloudZeroRoutesError::failed("perform CloudZero dry run export", error))?;
    Ok(Json(response))
}

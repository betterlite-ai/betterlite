use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use betterlite_models::cloudzero_endpoints::{CloudZeroExportRequest, CloudZeroExportResponse};
use betterlite_server_base::auth_context::AuthContext;

use super::auth::{caller_principal, require_proxy_admin};
use super::backend::{CloudZeroRunError, ExportRequest};
use super::body::{ValidationIssue, decode_body};
use super::error::CloudZeroRoutesError;
use super::state::CloudZeroRoutesState;
use crate::finops::cloudzero::schedule::ExportOperation;

pub(crate) async fn export_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<CloudZeroExportResponse>, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroExportRequest =
        decode_body(&body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    let operation = export_operation(&request.operation)?;
    let Some(backend) = state.backend.as_deref() else {
        return Err(CloudZeroRoutesError::failed(
            "perform CloudZero export",
            CloudZeroRunError::DatabaseMissing,
        ));
    };
    let settings = backend
        .read_settings()
        .await
        .map_err(|error| CloudZeroRoutesError::failed("perform CloudZero export", error))?;
    backend
        .export(
            settings,
            ExportRequest {
                limit: request.limit,
                operation,
                start_time_utc: request.start_time_utc,
                end_time_utc: request.end_time_utc,
            },
        )
        .await
        .map_err(|error| CloudZeroRoutesError::failed("perform CloudZero export", error))?;
    Ok(Json(CloudZeroExportResponse {
        message: String::from("CloudZero export completed successfully"),
        status: String::from("success"),
        records_exported: None,
        dry_run_data: None,
        summary: None,
    }))
}

fn export_operation(operation: &str) -> Result<ExportOperation, CloudZeroRoutesError> {
    match operation {
        "replace_hourly" => Ok(ExportOperation::ReplaceHourly),
        "sum" => Ok(ExportOperation::Sum),
        other => Err(CloudZeroRoutesError::Validation(vec![ValidationIssue {
            issue_type: "value_error",
            loc: vec![String::from("body"), String::from("operation")],
            msg: format!("Input should be 'replace_hourly' or 'sum', got {other:?}"),
        }])),
    }
}

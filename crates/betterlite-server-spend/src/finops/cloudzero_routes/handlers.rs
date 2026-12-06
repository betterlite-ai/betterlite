use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::finops::cloudzero_settings::{CloudZeroSettings, CloudZeroSettingsWrite};
use betterlite_models::cloudzero_endpoints::{
    CloudZeroExportRequest, CloudZeroExportResponse, CloudZeroInitRequest, CloudZeroInitResponse,
    CloudZeroSettingsUpdate, CloudZeroSettingsView,
};
use betterlite_server_base::auth_context::AuthContext;
use secrecy::ExposeSecret as _;

use super::auth::{caller_principal, require_admin_view, require_proxy_admin};
use super::backend::{CloudZeroRunError, CloudZeroStoreError, ExportRequest};
use super::body::{ValidationIssue, decode_body};
use super::error::CloudZeroRoutesError;
use super::response::{dry_run_response, export_response, init_response, settings_view};
use super::state::CloudZeroRoutesState;
use crate::finops::cloudzero::schedule::ExportOperation;

pub(crate) async fn get_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    match read_settings(&state, caller).await {
        Ok(view) => (StatusCode::OK, Json(view)).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn update_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    match update(&state, caller, &body).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn init_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    match initialize(&state, caller, &body).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn dry_run_export(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    match preview(&state, caller, &body).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn export_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    match deliver(&state, caller, &body).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(crate) async fn delete_settings(
    State(state): State<CloudZeroRoutesState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    match remove(&state, caller).await {
        Ok(answer) => (StatusCode::OK, Json(answer)).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn read_settings(
    state: &CloudZeroRoutesState,
    caller: Option<Extension<AuthContext>>,
) -> Result<CloudZeroSettingsView, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    require_admin_view(&principal)?;
    let backend = state
        .backend
        .as_deref()
        .ok_or(CloudZeroRoutesError::DatabaseMissing)?;
    let settings = backend
        .read_settings()
        .await
        .map_err(CloudZeroRoutesError::retrieve)?;
    Ok(settings_view(settings.as_ref()))
}

async fn update(
    state: &CloudZeroRoutesState,
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
) -> Result<CloudZeroInitResponse, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroSettingsUpdate =
        decode_body(body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    if !has_update_field(&request) {
        return Err(CloudZeroRoutesError::NoUpdateFields);
    }
    let backend = state
        .backend
        .as_deref()
        .ok_or(CloudZeroRoutesError::DatabaseMissing)?;
    let current = backend
        .read_settings()
        .await
        .map_err(CloudZeroRoutesError::update)?;
    let write = merged_settings(current.as_ref(), &request)?;
    backend
        .write_settings(write)
        .await
        .map_err(CloudZeroRoutesError::update)?;
    Ok(init_response("CloudZero settings updated successfully"))
}

async fn initialize(
    state: &CloudZeroRoutesState,
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
) -> Result<CloudZeroInitResponse, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroInitRequest =
        decode_body(body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    let Some(backend) = state.backend.as_deref() else {
        return Err(CloudZeroRoutesError::initialize(
            CloudZeroStoreError::DatabaseMissing,
        ));
    };
    let write = CloudZeroSettingsWrite {
        api_key: request.api_key,
        connection_id: request.connection_id,
        timezone: request.timezone,
    };
    backend
        .write_settings(write)
        .await
        .map_err(CloudZeroRoutesError::initialize)?;
    Ok(init_response("CloudZero settings initialized successfully"))
}

async fn preview(
    state: &CloudZeroRoutesState,
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
) -> Result<CloudZeroExportResponse, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroExportRequest =
        decode_body(body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    let Some(backend) = state.backend.as_deref() else {
        return Err(CloudZeroRoutesError::dry_run(
            CloudZeroRunError::DatabaseMissing,
        ));
    };
    let export = backend
        .dry_run(request.limit)
        .await
        .map_err(CloudZeroRoutesError::dry_run)?;
    dry_run_response(export).map_err(|error| CloudZeroRoutesError::DryRun {
        message: error.to_string(),
    })
}

async fn deliver(
    state: &CloudZeroRoutesState,
    caller: Option<Extension<AuthContext>>,
    body: &[u8],
) -> Result<CloudZeroExportResponse, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    let request: CloudZeroExportRequest =
        decode_body(body).map_err(CloudZeroRoutesError::Validation)?;
    require_proxy_admin(&principal)?;
    let operation = export_operation(&request.operation)?;
    let Some(backend) = state.backend.as_deref() else {
        return Err(CloudZeroRoutesError::export(
            CloudZeroRunError::DatabaseMissing,
        ));
    };
    let settings = backend
        .read_settings()
        .await
        .map_err(|error| CloudZeroRoutesError::Export {
            message: error.to_string(),
        })?;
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
        .map_err(CloudZeroRoutesError::export)?;
    Ok(export_response())
}

async fn remove(
    state: &CloudZeroRoutesState,
    caller: Option<Extension<AuthContext>>,
) -> Result<CloudZeroInitResponse, CloudZeroRoutesError> {
    let principal = caller_principal(caller)?;
    require_proxy_admin(&principal)?;
    let backend = state
        .backend
        .as_deref()
        .ok_or(CloudZeroRoutesError::DatabaseMissing)?;
    if !backend
        .delete_settings()
        .await
        .map_err(CloudZeroRoutesError::delete)?
    {
        return Err(CloudZeroRoutesError::DeleteMissing);
    }
    Ok(init_response("CloudZero settings deleted successfully"))
}

fn has_update_field(request: &CloudZeroSettingsUpdate) -> bool {
    request
        .api_key
        .as_ref()
        .is_some_and(|key| !key.expose_secret().is_empty())
        || request
            .connection_id
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        || request
            .timezone
            .as_deref()
            .is_some_and(|value| !value.is_empty())
}

// Each field the request supplies wins, and every other field comes from the stored settings.
fn merged_settings(
    current: Option<&CloudZeroSettings>,
    request: &CloudZeroSettingsUpdate,
) -> Result<CloudZeroSettingsWrite, CloudZeroRoutesError> {
    let api_key = request
        .api_key
        .clone()
        .or_else(|| current.and_then(|settings| settings.api_key.clone()))
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    let connection_id = request
        .connection_id
        .clone()
        .or_else(|| current.and_then(|settings| settings.connection_id.clone()))
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    let timezone = request
        .timezone
        .clone()
        .or_else(|| current.and_then(|settings| settings.timezone.clone()))
        .ok_or(CloudZeroRoutesError::SettingsMissing)?;
    Ok(CloudZeroSettingsWrite {
        api_key,
        connection_id,
        timezone,
    })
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

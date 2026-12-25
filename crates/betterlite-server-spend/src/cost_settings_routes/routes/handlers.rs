use std::future::{Future, ready};

use axum::Json;
use axum::body::Bytes;
use axum::extract::FromRequestParts;
use axum::extract::OriginalUri;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

use super::super::decode::CostManagementBody;
use super::super::decode::CostManagementKind;
use super::super::decode::DecodeError;
use super::super::decode::decode_request_body;
use super::super::port::ConfigOverlayPort;
use super::super::validate::ValidationFailure;
use super::BLOCK_UNPRICED;
use super::COST_DISCOUNT_CONFIG;
use super::COST_MARGIN_CONFIG;
use super::CostSettingsState;
use super::DISCOUNT_PREFIX;
use super::DISCOUNT_SUCCESS;
use super::MARGIN_PREFIX;
use super::MARGIN_SUCCESS;
use super::MISMATCH_DETAIL;
use super::NO_DATABASE;
use super::SETTING_PREFIX;
use super::SUCCESS_STATUS;
use super::SuccessReply;
use super::SwitchReply;
use super::ValuesReply;
use super::errors::configuration_failure;
use super::errors::save_failure;
use super::storage::map_value;
use super::storage::persist;
use super::storage::require_writable;
use super::values::stored_values;
use crate::cost_settings_routes::validate::validate_discount;
use crate::cost_settings_routes::validate::validate_margin;

#[derive(Clone, Copy)]
struct Adjustments {
    kind: CostManagementKind,
    key: &'static str,
    prefix: &'static str,
    success: &'static str,
    label: &'static str,
}

const DISCOUNT: Adjustments = Adjustments {
    kind: CostManagementKind::Discount,
    key: COST_DISCOUNT_CONFIG,
    prefix: DISCOUNT_PREFIX,
    success: DISCOUNT_SUCCESS,
    label: "cost discount",
};

const MARGIN: Adjustments = Adjustments {
    kind: CostManagementKind::Margin,
    key: COST_MARGIN_CONFIG,
    prefix: MARGIN_PREFIX,
    success: MARGIN_SUCCESS,
    label: "cost margin",
};

// a caller the cost settings routes require before they read or change a setting
pub(crate) struct Authorized;

impl FromRequestParts<CostSettingsState> for Authorized {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &CostSettingsState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        if parts.extensions.get::<AuthContext>().is_some() {
            ready(Ok(Self))
        } else {
            ready(Err(unauthenticated()))
        }
    }
}

pub(super) async fn get_cost_adjustment(
    State(state): State<CostSettingsState>,
    OriginalUri(uri): OriginalUri,
    _authorized: Authorized,
) -> Response {
    let settings = adjustments_for(uri.path());
    if !state.port.database_connected() {
        return configuration_failure(NO_DATABASE);
    }
    read_adjustment(&state, settings).await
}

pub(super) async fn cost_adjustment(
    State(state): State<CostSettingsState>,
    OriginalUri(uri): OriginalUri,
    _authorized: Authorized,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let settings = adjustments_for(uri.path());
    let managed = match decode_managed(&headers, &body, settings.kind) {
        Ok(managed) => managed,
        Err(error) => return error.into_response(),
    };
    update_adjustment(&state, settings, &managed).await
}

fn adjustments_for(path: &str) -> Adjustments {
    if path.ends_with(COST_MARGIN_CONFIG) {
        MARGIN
    } else {
        DISCOUNT
    }
}

pub(super) async fn get_unpriced_switch(
    State(state): State<CostSettingsState>,
    _authorized: Authorized,
) -> Response {
    (
        StatusCode::OK,
        Json(SwitchReply {
            enabled: state.port.block_unpriced(),
        }),
    )
        .into_response()
}

pub(super) async fn update_unpriced_switch(
    State(state): State<CostSettingsState>,
    _authorized: Authorized,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let enabled = match decode_managed(&headers, &body, CostManagementKind::BlockUnpriced) {
        Ok(CostManagementBody::BlockUnpriced { enabled }) => enabled,
        Ok(CostManagementBody::Discount(_) | CostManagementBody::Margin(_)) => {
            return configuration_failure(MISMATCH_DETAIL);
        }
        Err(error) => return error.into_response(),
    };
    if let Some(response) = require_writable(state.port.as_ref()).await {
        return response;
    }
    let _writer = match state.port.acquire_writer().await {
        Ok(permit) => permit,
        Err(error) => return save_failure(SETTING_PREFIX, &error.to_string()),
    };
    if let Some(response) = persist(
        state.port.as_ref(),
        BLOCK_UNPRICED,
        JsonValue::Bool(enabled),
        SETTING_PREFIX,
    )
    .await
    {
        return response;
    }
    (StatusCode::OK, Json(SwitchReply { enabled })).into_response()
}

fn decode_managed(
    headers: &HeaderMap,
    body: &[u8],
    kind: CostManagementKind,
) -> Result<CostManagementBody, DecodeError> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    decode_request_body(body, content_type, kind)
}

// the adjustment GET body: the persisted map, or {} when the load fails
async fn read_adjustment(state: &CostSettingsState, settings: Adjustments) -> Response {
    let snapshot = match state.port.reload_config().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!("Error fetching {} config: {error}", settings.label);
            // an empty typed map becomes the wire document, since json!({}) names the banned Map type
            return (
                StatusCode::OK,
                Json(ValuesReply {
                    values: serde_json::json!(JsonObject::new()),
                }),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        Json(ValuesReply {
            values: map_value(&snapshot, settings.key),
        }),
    )
        .into_response()
}

async fn update_adjustment(
    state: &CostSettingsState,
    settings: Adjustments,
    managed: &CostManagementBody,
) -> Response {
    if let Some(response) = require_writable(state.port.as_ref()).await {
        return response;
    }
    if let Err(failure) = validate_body(managed) {
        return failure.into_response();
    }
    let values = match stored_values(managed) {
        Ok(values) => values,
        Err(error) => return error.into_response(),
    };
    store_map(
        state.port.as_ref(),
        settings.key,
        settings.prefix,
        settings.success,
        &values,
    )
    .await
}

fn validate_body(managed: &CostManagementBody) -> Result<(), ValidationFailure> {
    match managed {
        CostManagementBody::Discount(amounts) => validate_discount(amounts),
        CostManagementBody::Margin(amounts) => validate_margin(amounts),
        CostManagementBody::BlockUnpriced { .. } => Ok(()),
    }
}

async fn store_map(
    port: &dyn ConfigOverlayPort,
    key: &'static str,
    prefix: &str,
    message: &'static str,
    values: &JsonValue,
) -> Response {
    let _writer = match port.acquire_writer().await {
        Ok(permit) => permit,
        Err(error) => return save_failure(prefix, &error.to_string()),
    };
    if let Some(response) = persist(port, key, values.clone(), prefix).await {
        return response;
    }
    (
        StatusCode::OK,
        Json(SuccessReply {
            message,
            status: SUCCESS_STATUS,
            values,
        }),
    )
        .into_response()
}

use axum::Json;
use axum::body::Bytes;
use axum::extract::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

use super::super::decode::CostManagementBody;
use super::super::decode::CostManagementKind;
use super::super::decode::decode_cost_management_body;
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
use super::errors::decode_failure;
use super::errors::validation_failure;
use super::storage::map_value;
use super::storage::persist;
use super::storage::require_writable;
use super::values::discount_values;
use super::values::margin_values;
use crate::cost_settings_routes::validate::validate_discount;
use crate::cost_settings_routes::validate::validate_margin;

pub(super) async fn get_cost_discount_config(
    State(state): State<CostSettingsState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    get_adjustment_config(&state, caller, COST_DISCOUNT_CONFIG, "cost discount").await
}

pub(super) async fn get_cost_margin_config(
    State(state): State<CostSettingsState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    get_adjustment_config(&state, caller, COST_MARGIN_CONFIG, "cost margin").await
}

async fn get_adjustment_config(
    state: &CostSettingsState,
    caller: Option<Extension<AuthContext>>,
    key: &str,
    label: &str,
) -> Response {
    let Some(Extension(_caller)) = caller else {
        return unauthenticated();
    };
    if !state.port.database_connected() {
        return configuration_failure(NO_DATABASE);
    }
    let snapshot = match state.port.reload_config().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!("Error fetching {label} config: {error}");
            return (
                StatusCode::OK,
                Json(ValuesReply {
                    values: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        Json(ValuesReply {
            values: map_value(&snapshot, key),
        }),
    )
        .into_response()
}

pub(super) async fn get_block_requests_for_models_without_pricing(
    State(state): State<CostSettingsState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(_caller)) = caller else {
        return unauthenticated();
    };
    (
        StatusCode::OK,
        Json(SwitchReply {
            enabled: state.port.block_unpriced(),
        }),
    )
        .into_response()
}

pub(super) async fn update_cost_discount_config(
    State(state): State<CostSettingsState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(_caller)) = caller else {
        return unauthenticated();
    };
    let amounts = match decode_cost_management_body(&body, CostManagementKind::Discount) {
        Ok(CostManagementBody::Discount(amounts)) => amounts,
        Ok(CostManagementBody::Margin(_) | CostManagementBody::BlockUnpriced { .. }) => {
            return configuration_failure(MISMATCH_DETAIL);
        }
        Err(error) => return decode_failure(error),
    };
    if let Err(response) = require_writable(state.port.as_ref()) {
        return response;
    }
    if let Err(failure) = validate_discount(&amounts) {
        return validation_failure(failure);
    }
    let values = match discount_values(&amounts) {
        Ok(values) => values,
        Err(error) => return decode_failure(error),
    };
    match persist(
        state.port.as_ref(),
        COST_DISCOUNT_CONFIG,
        values.clone(),
        DISCOUNT_PREFIX,
    )
    .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(SuccessReply {
                message: DISCOUNT_SUCCESS,
                status: SUCCESS_STATUS,
                values: &values,
            }),
        )
            .into_response(),
        Err(response) => response,
    }
}

pub(super) async fn update_cost_margin_config(
    State(state): State<CostSettingsState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(_caller)) = caller else {
        return unauthenticated();
    };
    let amounts = match decode_cost_management_body(&body, CostManagementKind::Margin) {
        Ok(CostManagementBody::Margin(amounts)) => amounts,
        Ok(CostManagementBody::Discount(_) | CostManagementBody::BlockUnpriced { .. }) => {
            return configuration_failure(MISMATCH_DETAIL);
        }
        Err(error) => return decode_failure(error),
    };
    if let Err(response) = require_writable(state.port.as_ref()) {
        return response;
    }
    if let Err(failure) = validate_margin(&amounts) {
        return validation_failure(failure);
    }
    let values = match margin_values(&amounts) {
        Ok(values) => values,
        Err(error) => return decode_failure(error),
    };
    match persist(
        state.port.as_ref(),
        COST_MARGIN_CONFIG,
        values.clone(),
        MARGIN_PREFIX,
    )
    .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(SuccessReply {
                message: MARGIN_SUCCESS,
                status: SUCCESS_STATUS,
                values: &values,
            }),
        )
            .into_response(),
        Err(response) => response,
    }
}

pub(super) async fn update_block_requests_for_models_without_pricing(
    State(state): State<CostSettingsState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(_caller)) = caller else {
        return unauthenticated();
    };
    let enabled = match decode_cost_management_body(&body, CostManagementKind::BlockUnpriced) {
        Ok(CostManagementBody::BlockUnpriced { enabled }) => enabled,
        Ok(CostManagementBody::Discount(_) | CostManagementBody::Margin(_)) => {
            return configuration_failure(MISMATCH_DETAIL);
        }
        Err(error) => return decode_failure(error),
    };
    if let Err(response) = require_writable(state.port.as_ref()) {
        return response;
    }
    let values = JsonValue::Bool(enabled);
    match persist(state.port.as_ref(), BLOCK_UNPRICED, values, SETTING_PREFIX).await {
        Ok(()) => (StatusCode::OK, Json(SwitchReply { enabled })).into_response(),
        Err(response) => response,
    }
}

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_config::sections::settings::JsonValue;
use serde::Serialize;

use self::handlers::get_block_requests_for_models_without_pricing;
use self::handlers::get_cost_discount_config;
use self::handlers::get_cost_margin_config;
use self::handlers::update_block_requests_for_models_without_pricing;
use self::handlers::update_cost_discount_config;
use self::handlers::update_cost_margin_config;
use super::decode::ValidationIssue;
use super::port::ConfigOverlayPort;

mod errors;
mod handlers;
mod storage;
mod values;

const BLOCK_UNPRICED: &str = "block_requests_for_models_without_pricing";
const COST_DISCOUNT_CONFIG: &str = "cost_discount_config";
const COST_MARGIN_CONFIG: &str = "cost_margin_config";
const DISCOUNT_PREFIX: &str = "Failed to update cost discount config: ";
const DISCOUNT_SUCCESS: &str = "Cost discount configuration updated successfully";
const LITELLM_SETTINGS: &str = "litellm_settings";
const MARGIN_PREFIX: &str = "Failed to update cost margin config: ";
const MARGIN_SUCCESS: &str = "Cost margin configuration updated successfully";
const MISMATCH_DETAIL: &str = "the decoded body does not match the route";
const NO_DATABASE: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";
const SETTING_PREFIX: &str = "Failed to update setting: ";
const STORE_MODEL_IN_DB_REQUIRED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";
const SUCCESS_STATUS: &str = "success";

#[derive(Clone)]
struct CostSettingsState {
    port: Arc<dyn ConfigOverlayPort>,
}

pub fn router(port: Arc<dyn ConfigOverlayPort>) -> Router {
    Router::new()
        .route(
            "/config/cost_discount_config",
            get(get_cost_discount_config).patch(update_cost_discount_config),
        )
        .route(
            "/config/cost_margin_config",
            get(get_cost_margin_config).patch(update_cost_margin_config),
        )
        .route(
            "/config/block_requests_for_models_without_pricing",
            get(get_block_requests_for_models_without_pricing)
                .patch(update_block_requests_for_models_without_pricing),
        )
        .with_state(CostSettingsState { port })
}

#[derive(Serialize)]
struct ErrorDetail<'message> {
    error: &'message str,
}

#[derive(Serialize)]
struct ObjectDetail<'message> {
    detail: ErrorDetail<'message>,
}

#[derive(Serialize)]
struct TextDetail {
    detail: String,
}

#[derive(Serialize)]
struct ValuesReply {
    values: JsonValue,
}

#[derive(Serialize)]
struct SuccessReply<'values> {
    message: &'static str,
    status: &'static str,
    values: &'values JsonValue,
}

#[derive(Serialize)]
struct SwitchReply {
    enabled: bool,
}

#[derive(Serialize)]
struct ValidationReply<'issues> {
    detail: &'issues [ValidationIssue],
}

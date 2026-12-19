pub mod error;
#[path = "prompt_cache_routes/fixtures/host.rs"]
pub mod fixtures;
pub mod predict;
pub mod requests;

use self::{predict::host::PredictionHost, requests::RequestsState};
use axum::{
    Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use betterlite_models::savings_pricing::context::SavingsPricingContext;
use std::sync::Arc;

pub const PREDICT_PATH: &str = "/cost/predict-cache";
pub const REQUESTS_PATH: &str = "/cost_optimization/prompt_caching/requests";

pub fn router<H, C>(host: Arc<H>, listing: Arc<RequestsState<C>>) -> Router
where
    H: PredictionHost + 'static,
    C: SavingsPricingContext + 'static,
{
    Router::new()
        .route(PREDICT_PATH, post(predict::handle::<H>))
        .with_state(host)
        .merge(
            Router::new()
                .route(REQUESTS_PATH, get(requests::handle::<C>))
                .with_state(listing),
        )
        .layer(DefaultBodyLimit::max(0x0010_0000))
}

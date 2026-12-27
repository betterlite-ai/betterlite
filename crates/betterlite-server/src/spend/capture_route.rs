pub mod error;
pub mod handler;
pub mod query;
#[cfg(debug_assertions)]
mod recording;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_provider::billing::BillingHttpGet;

use self::handler::CaptureRateHandle;
use super::capture_rate::store::{CapturedSpendSource, PostgresCapturedSpend};
use crate::state::shared::Shared;

pub const CAPTURE_RATE_PATH: &str = "/spend/capture_rate";

pub(crate) fn server_handle(shared: &Shared) -> CaptureRateHandle {
    let spend = shared
        .db
        .as_deref()
        .map(|store| -> Arc<dyn CapturedSpendSource> {
            Arc::new(PostgresCapturedSpend {
                store: store.clone(),
            })
        });
    CaptureRateHandle {
        spend,
        credentials: Arc::new(shared.live_secrets.clone()),
        http_get: billing_transport(shared),
    }
}

fn billing_transport(shared: &Shared) -> Arc<dyn BillingHttpGet> {
    #[cfg(debug_assertions)]
    if let Some(recording) = recording::RecordingBilling::select(&shared.environment) {
        return Arc::new(recording);
    }
    Arc::new(shared.client.clone())
}

pub fn routes(handle: CaptureRateHandle) -> Router {
    Router::new()
        .route(CAPTURE_RATE_PATH, get(handler::capture_rate))
        .with_state(handle)
}

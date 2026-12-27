pub mod error;
pub mod handler;
pub mod query;
#[cfg(debug_assertions)]
mod recording;

mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::routing::get;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_provider::billing::BillingHttpGet;
use rust_decimal::Decimal;

use self::handler::CaptureRateHandle;
use super::capture_rate::store::{
    CapturedSpendError, CapturedSpendRequest, CapturedSpendSource, PostgresCapturedSpend,
};
use crate::state::shared::{Shared, shared_stores};

pub const CAPTURE_RATE_PATH: &str = "/spend/capture_rate";

#[async_trait]
impl CapturedSpendSource for RoutedStores {
    async fn captured_by_day(
        &self,
        request: &CapturedSpendRequest<'_>,
    ) -> Result<BTreeMap<String, Decimal>, CapturedSpendError> {
        let source = PostgresCapturedSpend {
            store: self.read_target().clone(),
        };
        source.captured_by_day(request).await
    }
}

pub(crate) fn server_handle(shared: &Shared) -> CaptureRateHandle {
    let spend =
        shared_stores(shared).map(|stores| -> Arc<dyn CapturedSpendSource> { Arc::new(stores) });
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

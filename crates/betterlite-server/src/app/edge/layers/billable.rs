use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_billing::billable_category::BillableCategory;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_server_base::middleware::billable_request_metrics::BillableRequestMetrics;
use betterlite_server_base::middleware::billable_request_metrics::sink::{
    GatewayRequestSink, GatewayRequestSinkError,
};

use crate::state::shared::Shared;

struct AccumulatorSink(Arc<GatewayRequestAccumulator>);

impl GatewayRequestSink for AccumulatorSink {
    fn record(
        &self,
        category: BillableCategory,
        route: &str,
        status_code: StatusCode,
    ) -> Result<(), GatewayRequestSinkError> {
        self.0
            .record(category.as_str(), route, status_code.as_u16());
        Ok(())
    }
}

pub(crate) fn metrics(shared: &Arc<Shared>) -> Arc<BillableRequestMetrics> {
    let state = Arc::clone(shared);
    Arc::new(BillableRequestMetrics::new(
        Some(Box::new(move || {
            state.db.as_ref()?;
            Some(Arc::new(AccumulatorSink(Arc::clone(
                &state.gateway_requests,
            ))))
        })),
        None,
    ))
}

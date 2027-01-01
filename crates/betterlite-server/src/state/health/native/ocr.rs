use std::sync::Weak;

use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_route::aocr;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, OcrCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::ocr::aocr_request;
use betterlite_server_ops::health_native_backend::seams::OcrProbeCall;

use super::{reply, status_failure, unclassified};
use crate::api::ocr_wiring::client;
use crate::state::ServerState;

mod tests;

pub(super) struct OcrProbe(pub(super) Weak<ServerState>);

#[async_trait]
impl OcrProbeCall for OcrProbe {
    async fn ocr(&self, call: OcrCall) -> Result<HealthProbeReply, HealthProbeError> {
        let server = self
            .0
            .upgrade()
            .ok_or(OcrError::Unsupported("the proxy shut down"))
            .map_err(failure)?;
        let request = aocr_request(call)?;
        let ports = client(&server, None, request.config)
            .await
            .map_err(failure)?;
        let result = Box::pin(aocr(ports, request)).await.map_err(failure)?;
        let headers = result
            .extra
            .get("_hidden_params")
            .and_then(|hidden| transcode(hidden).ok());
        Ok(reply(headers.as_ref()))
    }
}

fn failure(error: OcrError) -> HealthProbeError {
    match error.http_status_code() {
        Some(status) => status_failure(status, error),
        None => unclassified(error),
    }
}

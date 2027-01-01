use std::collections::BTreeMap;
use std::sync::Weak;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_ocr::json::Object;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_input::arguments::consumed_optional_param_names;
use betterlite_ocr::ocr_input::{LiteLLMOcrRequest, OcrConnectionInputs, OcrDocumentInput};
use betterlite_ocr::ocr_route::aocr;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, OcrCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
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
        let request = prepare(call).map_err(failure)?;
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

fn prepare(call: OcrCall) -> Result<LiteLLMOcrRequest, OcrError> {
    let fields = &call.parameters;
    let model = text(fields, "model").ok_or(OcrError::MissingField("model"))?;
    let provider = text(fields, "custom_llm_provider");
    let option_names = consumed_optional_param_names(model, provider)?;
    let mut options = Object::new();
    for field in option_names {
        if let Some(value) = fields.get(field) {
            options.insert(
                field.to_owned(),
                transcode(value).map_err(|_error| invalid(field))?,
            );
        }
    }
    let mut connection = OcrConnectionInputs {
        api_key: call.api_key,
        api_base: text(fields, "api_base").map(str::to_owned),
        extra_headers: Object::new(),
        timeout: None,
        input_sources: BTreeMap::new(),
    };
    if let Some(headers) = fields.get("extra_headers") {
        connection.extra_headers = transcode(headers).map_err(|_error| invalid("extra_headers"))?;
    }
    if let Some(Json::Number(number)) = fields.get("timeout") {
        connection.timeout = Some(
            Duration::try_from_secs_f64(number.as_f64().ok_or_else(|| invalid("timeout"))?)
                .map_err(|_error| invalid("timeout"))?,
        );
    }
    LiteLLMOcrRequest::from_inputs(
        model,
        OcrDocumentInput::Document(call.document),
        provider,
        options,
        connection,
    )
}

fn invalid(field: &str) -> OcrError {
    OcrError::RequestField {
        path: field.to_owned(),
    }
}

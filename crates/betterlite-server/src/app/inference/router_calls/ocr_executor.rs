use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape as _;
use betterlite_error::dispatch::{DispatchInput, dispatch};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_ocr::ocr_input::OcrDocumentInput;
use betterlite_ocr::response::OCRResponse;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock as _};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::upload_handoff::UploadHandoff;
use super::{CallExecutors, RouterCallsError};
use crate::api::ocr_routes::dispatch::{Failed, Source, execute, provider_headers};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::route_ports::router_metadata;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";
const NATIVE: &str = "provider_native_response";

struct OcrExecutor {
    server: Weak<ServerState>,
    uploads: Arc<UploadHandoff<OcrDocumentInput>>,
    metadata: AttemptMetadata,
    runtime: Runtime,
}

pub(crate) fn ocr_executors(
    state: &Arc<ServerState>,
    uploads: &Arc<UploadHandoff<OcrDocumentInput>>,
) -> Result<CallExecutors, RouterCallsError> {
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(OcrExecutor {
        server: Arc::downgrade(state),
        uploads: Arc::clone(uploads),
        metadata: router_metadata(state)?,
        runtime: Runtime {
            start: Instant::now(),
        },
    });
    Ok(vec![("aocr".to_owned(), executor)])
}

impl OcrExecutor {
    fn upload(&self, data: &mut Object) -> Result<Option<OcrDocumentInput>, GenericError> {
        let Some(JsonValue::Object(document)) = data.get("document") else {
            return Ok(None);
        };
        if document.get("type").and_then(JsonValue::as_str) != Some("file") {
            return Ok(None);
        }
        let Some(JsonValue::String(key)) = document.get("file") else {
            return Err(GenericError::from(plain_error(
                "missing upload key for the OCR document",
            )));
        };
        let held = self.uploads.get(key)?;
        data.remove("document");
        Ok(Some(OcrDocumentInput::clone(&held)))
    }
}

fn failed(server: &ServerState, target: (&str, Option<&str>), raised: Failed) -> GenericError {
    let (model, explicit) = target;
    let resolved: Option<&str> = raised.provider;
    let error = raised.error;
    let status = error.http_status_code().unwrap_or(500);
    // before its request was built a call names the provider it asked for, the model's prefix or the default, Mistral
    let provider = resolved.unwrap_or_else(|| {
        explicit
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| model.split_once('/').map_or("mistral", |(name, _)| name))
    });
    let raw = provider_failure(status, &error.to_string(), model, provider, "Exception");
    let class = dispatch(
        &DispatchInput::Raw(Box::new(raw)),
        &server.executor.redactor,
    );
    let failure = GenericError::from(class);
    match provider_headers(&error) {
        Some(headers) => failure.with_response_headers(headers.iter().cloned().collect()),
        None => failure,
    }
}

fn hidden_params(args: &RequestMap, response: &OCRResponse) -> Result<HiddenParams, GenericError> {
    let mut hidden = HiddenParams::new();
    if let Some(id) = model_info_id(args) {
        hidden.insert("model_id".to_owned(), Json::Text(id.to_owned()));
    }
    if let Some(base) = args.get("api_base") {
        hidden.insert("api_base".to_owned(), base.clone());
    }
    if let Some(native) = &response.provider_native_response {
        let kept = converted(native).map_err(GenericError::from)?;
        hidden.insert(NATIVE.to_owned(), kept);
    }
    Ok(hidden)
}

#[async_trait]
impl GenericCallExecutor for OcrExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| GenericError::from(plain_error("the server has shut down")))?;
        let start = self.runtime.now();
        let mut data: Object = converted(&request.args).map_err(GenericError::from)?;
        let upload = self.upload(&mut data)?;
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let provider = data
            .get("custom_llm_provider")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let response = execute(&server, data, upload, Source::Routed)
            .await
            .map_err(|error| failed(&server, (&model, provider.as_deref()), error))?;
        let mut body: Json = converted(&response).map_err(GenericError::from)?;
        let hidden = hidden_params(&request.args, &response)?;
        if let Json::Object(fields) = &mut body {
            fields.insert(HIDDEN_PARAMS.to_owned(), Json::Object(hidden));
        }
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: request.args.get("model").and_then(Json::optional_str),
            request: &request.args,
            times: CallTimes {
                start,
                end: self.runtime.now(),
            },
            answer: None,
        };
        update_answer(&self.metadata, &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}

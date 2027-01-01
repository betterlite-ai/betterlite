use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_bedrock::image_call::transport::{
    ClientFactory, ImageReply, ImageRequest, ImageTransport, TransferError,
};
use betterlite_core::api::bfl::generation_call::submit::{
    SubmitError, SubmitRequest, SubmitTransport,
};
use betterlite_core::api::bfl::poll::PollTransport;
use betterlite_core::api::image_generation_call::error::provider_failure;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::{
    ClientSource, WriteRequest, WriteTransport,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::routes::CallType;
use betterlite_error::dispatch::{RawException, RawExceptionBody};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, process_response_headers,
};
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::image_generation::transport::ImageGenerationTransport;
use betterlite_openai::request::is_credential_header;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use http::HeaderMap;
use serde::Deserialize;
use url::Url;

use super::provider::{EDIT, ImageProvider};
use super::success::{ImageMetadata, deployment_cost, reported_cost};
use super::{ImageCalls, error};
use crate::app::inference::router_calls::responses_read_executors::handoff::carry_call_details;

// Read the original usage without copying inline images or provider extensions.
#[derive(Deserialize)]
pub struct EditUsage {
    pub(super) usage: Option<ImageParams>,
}

// openai.APIError.body is the inner error object, while its string also contains the type and code.
#[must_use]
pub fn decode_generation_error(bytes: &[u8]) -> Option<RawExceptionBody> {
    let mut body: RawExceptionBody = serde_json::from_slice(bytes).ok()?;
    if let Some(detail) = body.error.take() {
        body.kind = detail.kind;
        body.param = detail.param;
        body.code = detail.code;
        body.message = detail.message;
    }
    Some(body)
}

// Per attempt. Only the transport and the provider transforms can populate this record.
#[derive(Default)]
pub(crate) struct Recorded {
    pub(super) image: ImageMetadata,
    pub(crate) headers: Option<ResponseHeaders>,
    pub(super) additional: AdditionalHeaders,
    pub(crate) class: Option<ErrorClass>,
    pub(super) provider: String,
    pub(crate) raw: Option<Box<RawException>>,
}

impl Recorded {
    pub(crate) fn edit_headers(&mut self, deployment: &ChatDeployment) {
        for (name, value) in [
            ("x-litellm-model-name", &deployment.litellm_model),
            ("x-litellm-model-group", &deployment.model_group),
        ] {
            self.additional
                .insert(name.to_owned(), Json::Text(value.clone()));
        }
    }

    pub(crate) async fn image_metadata(
        mut self,
        provider: &ImageProvider,
        deployment: &ChatDeployment,
        reply: &Json,
        operation: &str,
    ) -> ImageParams {
        let call_type = match operation {
            EDIT => CallType::AimageEdit,
            _other => CallType::AimageGeneration,
        };
        self.additional.extend(self.image.hidden.additional_headers);
        let mut hidden = ImageParams::new();
        let model = &deployment.litellm_model;
        let supplied = self.additional.get(RESPONSE_COST_HEADER);
        if model.starts_with("openrouter/") || operation == EDIT && model.starts_with("gemini/") {
            let mut cost = supplied.cloned().and_then(reported_cost);
            if cost.is_none()
                && let Some(server) = provider.server.upgrade()
            {
                let params = self.image.optional_params;
                let calculation = deployment_cost(&server, deployment, reply, call_type, params);
                cost = Box::pin(calculation).await;
            }
            if let Some(amount) = cost {
                hidden.insert("response_cost".to_owned(), amount);
            }
        } else if let Some(Json::Number(cost)) = supplied {
            hidden.insert("response_cost".to_owned(), Json::Number(cost.clone()));
        }
        if let Some(details) = self.image.hidden.response_cost_details {
            hidden.insert("response_cost_details".to_owned(), Json::Object(details));
        }
        if let Some(returned) = self.image.hidden.model {
            hidden.insert("model".to_owned(), returned);
        }
        let headers = Json::Object(self.additional);
        hidden.insert("additional_headers".to_owned(), headers);
        hidden
    }
}

#[derive(Clone, Copy)]
pub(super) enum Reply {
    Sdk,
    Google,
    Http,
    Bfl,
}

#[derive(Clone)]
pub(crate) struct RecordingClient {
    pub(crate) inner: ProxiedClient,
    pub(super) extra: HeaderMap,
    pub(crate) record: Arc<Mutex<Recorded>>,
    // the router and a direct call both hand litellm.aimage_edit the request's own object; a call with no request object leaves it None
    pub(crate) logging: Option<LoggingHandle>,
    // the litellm_call_id and model_info the router's kwargs hand image_edit, which provider defaults may filter from the options
    pub(crate) logged_kwargs: ImageParams,
}

impl From<&ImageCalls> for RecordingClient {
    fn from(calls: &ImageCalls) -> Self {
        Self {
            inner: calls.executor.client.clone(),
            extra: HeaderMap::new(),
            record: Arc::default(),
            logging: None,
            logged_kwargs: ImageParams::new(),
        }
    }
}

impl RecordingClient {
    // the handler logged pre_call on a state of the edit's own, so its details move onto the request's object
    pub(super) fn carry(&self, provider: &mut LoggingState) {
        if let Some(handle) = &self.logging {
            carry_call_details(handle, provider);
        }
    }

    pub(super) fn record_image(&self, mut metadata: ImageMetadata) {
        // Pricing takes mapped image options and must not receive the request's credential headers.
        metadata.optional_params.shift_remove("extra_headers");
        let mut record = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        record.image = metadata;
    }

    pub(super) fn mapped(&self, class: ErrorClass, message: String) -> ImageRouteFailure {
        let status = class.metadata().status_code;
        let mut recorded = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.class = Some(class);
        error::provider_failure(status, message)
    }

    pub(super) fn received(&self, response: &UpstreamResponse, source: Reply) {
        let headers = ResponseHeaders::from(&response.headers);
        let mut record = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        // BFL polling and Bedrock invoke construct fresh responses. Only failures use their raw headers.
        if !matches!(source, Reply::Bfl) {
            record.additional = process_response_headers(HeaderSource::Upstream(&headers.0));
        }
        record.headers = Some(headers);
        if matches!(source, Reply::Sdk | Reply::Google) && !(200..=299).contains(&response.status) {
            let text = decode_replacing_invalid(&response.body);
            let mut raw =
                provider_failure(response.status, &text, "", &record.provider, "APIError");
            if matches!(source, Reply::Sdk) {
                raw.body = decode_generation_error(&response.body);
            }
            record.raw = Some(Box::new(raw));
        }
    }
}

fn protect_credentials(headers: &mut HeaderMap) {
    for (name, value) in headers {
        value.set_sensitive(value.is_sensitive() || is_credential_header(name.as_str()));
    }
}

impl ImageGenerationTransport for RecordingClient {
    async fn generate(
        &self,
        mut request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        protect_credentials(&mut request.headers);
        let response = self.inner.generate(request).await?;
        self.received(&response, Reply::Sdk);
        Ok(response)
    }
}

impl ClientSource for RecordingClient {
    type Client = Self;

    fn client(&self, _ssl_verify: Option<bool>) -> Result<Self, ClientError> {
        Ok(self.clone())
    }
}

impl WriteTransport for RecordingClient {
    fn default_timeout(&self) -> Duration {
        self.inner.default_timeout()
    }

    async fn send(&self, mut request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        protect_credentials(&mut request.headers);
        let response = WriteTransport::send(&self.inner, request).await?;
        self.received(&response, Reply::Http);
        Ok(response)
    }
}

impl TranscriptionTransport for RecordingClient {
    async fn send(&self, mut request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        request.headers.extend(self.extra.clone());
        protect_credentials(&mut request.headers);
        let response = TranscriptionTransport::send(&self.inner, request).await?;
        self.received(&response, Reply::Google);
        Ok(response)
    }
}

impl SubmitTransport for RecordingClient {
    async fn post(&self, request: SubmitRequest) -> Result<UpstreamResponse, SubmitError> {
        let response = SubmitTransport::post(&self.inner, request).await?;
        self.received(&response, Reply::Bfl);
        Ok(response)
    }
}

impl PollTransport for RecordingClient {
    async fn get(&self, url: Url, headers: HeaderMap) -> Result<UpstreamResponse, TransportError> {
        let response = self.inner.get(url, headers).await?;
        self.received(&response, Reply::Bfl);
        Ok(response)
    }
}

impl ClientFactory for RecordingClient {
    type Client = Self;

    fn sync_client(&self) -> Self {
        self.clone()
    }

    fn async_client(&self, timeout: Option<Duration>) -> Self {
        Self {
            inner: self.inner.async_client(timeout),
            record: Arc::clone(&self.record),
            extra: self.extra.clone(),
            logging: self.logging.clone(),
            logged_kwargs: self.logged_kwargs.clone(),
        }
    }
}

impl ImageTransport for RecordingClient {
    async fn post(&self, request: ImageRequest) -> Result<ImageReply, TransferError> {
        let response = ImageTransport::post(&self.inner, request).await?;
        let headers = response.headers.iter().cloned().collect();
        let mut recorded = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.headers = Some(headers);
        Ok(response)
    }
}

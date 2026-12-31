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
use betterlite_error::dispatch::{RawException, RawExceptionBody};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::image_generation::transport::ImageGenerationTransport;
use betterlite_openai::request::is_credential_header;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use http::HeaderMap;
use url::Url;

use super::{ImageCalls, error};

// Per attempt. Only the transport and the provider transforms can populate this record.
#[derive(Default)]
pub(crate) struct Recorded {
    pub(crate) headers: Option<ResponseHeaders>,
    pub(crate) additional: AdditionalHeaders,
    pub(crate) class: Option<ErrorClass>,
    pub(crate) openai: Option<Box<RawException>>,
}

#[derive(Clone)]
pub(crate) struct RecordingClient {
    pub(crate) inner: ProxiedClient,
    pub(crate) record: Arc<Mutex<Recorded>>,
}

impl From<&ImageCalls> for RecordingClient {
    fn from(calls: &ImageCalls) -> Self {
        Self {
            inner: calls.executor.client.clone(),
            record: Arc::default(),
        }
    }
}

impl RecordingClient {
    pub(super) fn set_additional(&self, headers: AdditionalHeaders) {
        let mut recorded = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.additional = headers;
    }

    pub(super) fn mapped(&self, class: ErrorClass, message: String) -> ImageRouteFailure {
        let status = class.metadata().status_code;
        let mut recorded = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.class = Some(class);
        error::provider_failure(status, message)
    }

    pub(super) fn received(&self, response: &UpstreamResponse) {
        let headers = ResponseHeaders::from(&response.headers);
        let mut recorded = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.headers = Some(headers);
    }

    fn openai_generation(&self, response: &UpstreamResponse) {
        self.received(response);
        if (200..=299).contains(&response.status) {
            return;
        }
        let text = decode_replacing_invalid(&response.body);
        let mut raw = provider_failure(response.status, &text, "", "openai", "APIError");
        // openai.APIError.body is the inner error object, while its string also contains the type and code.
        if let Ok(mut body) = serde_json::from_slice::<RawExceptionBody>(&response.body) {
            if let Some(detail) = body.error.take() {
                body.kind = detail.kind;
                body.param = detail.param;
                body.code = detail.code;
                body.message = detail.message;
            }
            raw.body = Some(body);
        }
        let mut recorded = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.openai = Some(Box::new(raw));
    }
}

fn protect_credentials(headers: &mut HeaderMap) {
    for (name, value) in headers {
        if is_credential_header(name.as_str()) {
            value.set_sensitive(true);
        }
    }
}

impl ImageGenerationTransport for RecordingClient {
    async fn generate(
        &self,
        mut request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        protect_credentials(&mut request.headers);
        let response = self.inner.generate(request).await?;
        self.openai_generation(&response);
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
        self.received(&response);
        Ok(response)
    }
}

impl TranscriptionTransport for RecordingClient {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        let response = TranscriptionTransport::send(&self.inner, request).await?;
        self.received(&response);
        Ok(response)
    }
}

impl SubmitTransport for RecordingClient {
    async fn post(&self, request: SubmitRequest) -> Result<UpstreamResponse, SubmitError> {
        let response = SubmitTransport::post(&self.inner, request).await?;
        self.received(&response);
        Ok(response)
    }
}

impl PollTransport for RecordingClient {
    async fn get(&self, url: Url, headers: HeaderMap) -> Result<UpstreamResponse, TransportError> {
        let response = self.inner.get(url, headers).await?;
        self.received(&response);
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

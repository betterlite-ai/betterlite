use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_core::api::vertex_partner_bindings::GemmaStreamError;
use betterlite_core::api::vertex_partner_bindings::gemma_stream_factory;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_vertex::gemma_call::error::FailureStatus;
use betterlite_vertex::gemma_call::execute as gemma_execute;
use betterlite_vertex::gemma_call::plan::{GemmaCall, Invocation};
use betterlite_vertex::gemma_envelope::post::{
    GemmaPost, PostFuture, PostReply, PostRequest, Timeout,
};
use betterlite_vertex::gemma_envelope::response::{GemmaReply, SingleResponseStreamFactory};
use betterlite_vertex::model_policy::error::VertexAiError;
use http::header::InvalidHeaderName;
use http::header::InvalidHeaderValue;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use url::ParseError;
use url::Url;
use uuid::Uuid;

use super::http::{convert, internal_error};
use super::selection::stream_flag;
use super::{EndpointCall, PROVIDER, VertexPartnerResult};

pub(super) struct GemmaProxy<'client>(&'client ProxiedClient);

#[derive(Debug, thiserror::Error)]
pub(super) enum GemmaPostFailure {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Url(#[from] ParseError),
    #[error(transparent)]
    HeaderName(#[from] InvalidHeaderName),
    #[error(transparent)]
    HeaderValue(#[from] InvalidHeaderValue),
}

impl FailureStatus for GemmaPostFailure {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Transport(TransportError::Deadline(_) | TransportError::ConnectTimeout(_)) => {
                Some(408)
            }
            Self::Transport(_) | Self::Url(_) | Self::HeaderName(_) | Self::HeaderValue(_) => None,
        }
    }
}

impl GemmaPost for GemmaProxy<'_> {
    type Failure = GemmaPostFailure;

    fn post<'request>(
        &'request self,
        request: PostRequest<'request>,
        timeout: Timeout,
    ) -> PostFuture<'request, Self::Failure> {
        Box::pin(async move {
            let url = Url::parse(request.url)?;
            let mut headers = HeaderMap::new();
            for (name, value) in request.headers {
                headers.insert(
                    HeaderName::try_from(name.as_str())?,
                    HeaderValue::try_from(value.as_str())?,
                );
            }
            let deadline = match timeout {
                Timeout::Explicit(Some(deadline)) => deadline,
                Timeout::Explicit(None) | Timeout::ClientDefault => self.0.limits.read_timeout,
            };
            let response = self
                .0
                .send_following(OutboundRequest {
                    method: Method::POST,
                    url,
                    query: Vec::new(),
                    headers,
                    body: RequestBody::Json(request.body.to_vec()),
                    deadline,
                })
                .await?
                .buffered(self.0.limits.body_bytes)
                .await?;
            Ok(PostReply {
                status: response.status,
                body: response.body,
            })
        })
    }
}

pub(super) struct GemmaFactory;

impl SingleResponseStreamFactory for GemmaFactory {
    type Stream = Result<BridgeStream, GemmaStreamError>;

    fn wrap_single_response(&self, response: &ChatResponse) -> Self::Stream {
        gemma_stream_factory(response, PROVIDER, &response.model, StreamStamps::default())
    }
}

pub(super) async fn execute(
    client: &ProxiedClient,
    call: &EndpointCall,
) -> Result<VertexPartnerResult, VertexAiError> {
    let mut params = call.optional_params.clone();
    let stream = stream_flag(&mut params)?;
    let converted = convert(&params)?;
    let invocation = GemmaCall {
        model: &call.model,
        messages: &call.messages,
        optional_params: &converted,
        api_base: call.api_base.as_deref(),
        credentials: &call.access_token,
        stream,
        invocation: Invocation::Async,
        timeout: call.timeout,
        identifier: Uuid::new_v4,
        clock: system_clock,
    };
    let transport = GemmaProxy(client);
    match gemma_execute::completion::<GemmaProxy<'_>, _, _>(
        &invocation,
        None,
        &transport,
        &GemmaFactory,
    )
    .await
    .map_err(|error| VertexAiError {
        status_code: error.status_code(),
        message: error.to_string(),
        headers: None,
    })? {
        GemmaReply::Response(response) => Ok(VertexPartnerResult::Chat(response)),
        GemmaReply::Stream(Ok(frames)) => Ok(VertexPartnerResult::Stream(frames)),
        GemmaReply::Stream(Err(error)) => Err(internal_error(error)),
    }
}

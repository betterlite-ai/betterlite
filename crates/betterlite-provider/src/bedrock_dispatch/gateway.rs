use self::failure::mapped_failure;
use self::stream_failure::stream_error;
use super::transform::Inputs;
use super::{BedrockChat, BedrockChatPrepared, BedrockChatResult, Completion, Frames};
use super::{credentials, environment, frames, nova, platform, reply, request, simulation, wire};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind, success,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use betterlite_bedrock::agentcore_stream::transport::StreamHead;
use betterlite_bedrock::converse_call::prepare::CallPlan;
use betterlite_bedrock::invoke_events::fake::FakeStream;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_error::{envelope::WireField, proxy_exception::openai_error_type_for};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::params::ParameterError;
use betterlite_models::source::CatalogSnapshot;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use futures_util::stream::BoxStream;
use futures_util::{FutureExt as _, StreamExt as _};
use http::HeaderMap;
use std::sync::{Mutex, PoisonError};
use std::{error::Error as Cause, io::Error, sync::Arc};
use std::{fmt, ptr};

#[derive(Clone)]
#[rustfmt::skip]
pub(crate) struct Prepared {
    pub(crate) snapshot: Arc<CatalogSnapshot>,
    pub(crate) completion: Completion, pub(crate) chat: ChatOperation, pub(crate) shared: Arc<AnthropicRuntime>, pub(crate) index: usize,
    text_headers: Option<Arc<TextHeaders>>,
    // The stream decoder still needs the Converse tool mappings after execute returns.
    pub(crate) carried: Arc<Mutex<Carried>>,
}
#[derive(Default)]
#[rustfmt::skip]
pub(crate) struct Carried {
    pub(crate) plan: Option<Box<CallPlan>>, pub(crate) json_mode: Option<bool>,
    // The simulated Invoke stream converts the buffered body before decode runs.
    pub(crate) fake: Option<FakeStream>,
}
impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bedrock")
            .field("completion", &self.completion)
            .finish_non_exhaustive()
    }
}
impl Prepared {
    // Only the signing input gets plaintext caller headers. Decode keeps the original plan.
    pub(super) async fn sign(&self, inputs: &Inputs<'_>) -> Result<wire::Signed, OperationError> {
        let mut call;
        let mut signing = Inputs { ..*inputs };
        if let Some(text) = &self.text_headers {
            call = self.completion.clone();
            call.headers = TextHeaders::wire_values(&text.merged).into_iter().collect();
            environment::validate(&mut call, inputs.runtime, inputs.index, inputs.deployment)?;
            signing.call = &call;
        }
        wire::SignCall {
            shared: &self.shared,
            inputs: &signing,
            snapshot: &self.snapshot,
        }
        .send()
        .await
    }

    pub(crate) fn buffered_result(
        &self,
        body: Vec<u8>,
    ) -> Result<BedrockChatResult, OperationError> {
        if self.completion.stream.0 {
            Ok(BedrockChatResult::Stream(frames::fake(self, &body)?))
        } else {
            Ok(BedrockChatResult::Complete(body))
        }
    }
}
#[derive(thiserror::Error)]
#[error("invalid Bedrock data")]
struct Invalid<E>(#[source] E);
impl<E> fmt::Debug for Invalid<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Invalid Bedrock data")
    }
}

#[rustfmt::skip]
pub(crate) fn rejected<E>(error: E) -> OperationError where E: Cause + Send + Sync + 'static {
    let source = serde_json::Error::io(Error::other(Invalid(error)));
    OperationError::Parameters {
        source: ParameterError::Encode { source },
    }
}
#[rustfmt::skip]
pub(super) fn malformed<E>(error: E) -> OperationError where E: Cause + Send + Sync + 'static {
    OperationError::Decode {
        operation: "Bedrock chat",
        source: serde_json::Error::io(Error::other(Invalid(error))),
    }
}
#[rustfmt::skip]
pub(super) fn classified<E>(status: Option<u16>, error: E) -> OperationError where E: Cause + Send + Sync + 'static {
    match status {
        Some(code @ (401 | 408)) => provider_error(code, error),
        Some(_) | None => rejected(error)
    }
}

#[derive(thiserror::Error)]
#[error("Bedrock service failure ({status})")]
#[rustfmt::skip]
pub struct ServiceFailure {
    pub(super) status: u16, #[source] pub(super) cause: Error,
}
impl fmt::Debug for ServiceFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceFailure")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}
impl ServiceFailure {
    #[must_use]
    pub fn response(&self) -> UpstreamResponse {
        let mut failure = stream_error("bedrock", "", self.status, &self.cause.to_string());
        failure.body.error.message = self.to_string();
        if failure.body.error.error_type == WireField::Null {
            failure.body.error.error_type =
                WireField::Text(openai_error_type_for(failure.status).to_owned());
        }
        UpstreamResponse {
            status: failure.status,
            headers: HeaderMap::new(),
            body: serde_json::to_vec(&failure.body).unwrap_or_default(),
        }
    }
}

// OperationError has no service-specific variant, so the route recovers the status from the typed source chain.
#[must_use]
pub fn service_failure(error: &OperationError) -> Option<&ServiceFailure> {
    let mut next = error.source();
    while let Some(source) = next {
        if let Some(failure) = source.downcast_ref::<ServiceFailure>() {
            return Some(failure);
        }
        next = source.source();
    }
    None
}

#[rustfmt::skip]
pub(super) fn provider_error<E>(status: u16, error: E) -> OperationError where E: Cause + Send + Sync + 'static {
    rejected(ServiceFailure {
        status,
        cause: Error::other(error),
    })
}
pub(super) fn unavailable() -> OperationError {
    OperationError::UnavailableAdapter {
        provider: "bedrock".to_owned(),
    }
}
fn unsupported() -> OperationError {
    OperationError::UnsupportedOperation {
        provider: "bedrock".to_owned(),
        operation: "non-chat".to_owned(),
    }
}
impl Adapter for BedrockChat {
    const NAME: &'static str = "bedrock";
#[rustfmt::skip]
    fn prepare( &self, operation: &OperationRequest, deployment: &Deployment, catalog: &CatalogCapabilities, ) -> Result<PreparedRequest, OperationError> {
        let (chat, stream) = match operation.kind() {
            RequestKind::Chat(chat) => (chat, false),
            RequestKind::Stream(chat) => (chat, true),
            RequestKind::Embedding(_) | RequestKind::Other => return Err(unsupported()),
        };
        let (shared, runtime, index) = deployment.bedrock()?;
        let mut input = request::parameters(chat, deployment, stream, *self)?;
        let snapshot = shared.catalog_store.load();
        request::configure(&shared.catalogs.model_cost(&snapshot).map, runtime, index, deployment, &mut input)?;
        let mut completion = request::resolve(input, runtime, catalog)?;
        if *self == Self::Nova {
            return nova::prepare(chat, deployment, &completion);
        }
        let attached = chat.request.text_headers.as_ref();
        let text_headers = attached.filter(|text| !text.merged.is_empty()).map(Arc::clone);
        if text_headers.is_none() {
            environment::validate(&mut completion, runtime, index, deployment)?;
        }
        if matches!(completion.tag, Tag::AgentCore | Tag::InvokeAgent) {
            environment::agent(&mut completion, chat, deployment)?;
        }
        let prepared = Prepared {
            snapshot,
            text_headers,
            completion,
            chat: chat.clone(),
            shared: deployment.anthropic.clone().ok_or_else(unavailable)?,
            index,
            carried: Arc::default(),
        };
        Ok(PreparedRequest::BedrockChat(BedrockChatPrepared(Box::new(
            prepared,
        ))))
    }

    // a Runtime, Mantle or Nova chat reads its get_secret names here, so the sync prepare and execute both see the per-call values
    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        credentials::stage(*self, request, deployment).await
    }

#[rustfmt::skip]
    async fn execute( &self, client: &ProxiedClient, prepared: &PreparedRequest, deployment: &Deployment, ) -> Result<Upstream, OperationError> {
        if *self == Self::Nova { return OpenAi.execute(client, prepared, deployment).await; }
        let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else { return Err(unsupported()); };
        let (shared, runtime, index) = deployment.bedrock()?;
        if inner.index != index || !ptr::addr_eq(shared, inner.shared.as_ref()) { return Err(unavailable()); }
        let live = platform::live_platform_environment(&shared.secrets, &inner.completion, runtime, index).await?;
        let inputs = Inputs { runtime, index, chat: &inner.chat, call: &inner.completion, deployment, platform: &live };
        let signed = inner.sign(&inputs).await?;
        let request = wire::http(signed.request, deployment.timeout)?;
        let mut state = Carried { plan: signed.plan, json_mode: signed.json_mode, fake: None };
        let mut upstream = if simulation::uses_invoke(inputs.call) {
            simulation::send(&inputs, shared, &request, client, &mut state).boxed().await?
        } else {
            request.send(client, inputs.call.stream.0 && !signed.fake).await?
        };
        if let Upstream::Buffered(raw) = &mut upstream && raw.status < 400 && state.fake.is_none() {
            let data = serde_json::from_slice(&request.http.body).map_err(rejected)?;
            raw.body = reply::decode(&inputs, shared, raw, data, &state).boxed().await?;
        }
        if matches!(upstream, Upstream::Buffered(_)) { state.plan = None; }
        *inner.carried.lock().unwrap_or_else(PoisonError::into_inner) = state;
        Ok(upstream)
    }

#[rustfmt::skip]
    fn decode( &self, prepared: &PreparedRequest, upstream: Upstream, ) -> Result<OperationResult, OperationError> {
        let provider = match self {
            Self::Runtime => Self::NAME,
            Self::Mantle => "bedrock_mantle",
            Self::Nova => return OpenAi.decode(prepared, upstream),
        };
        let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
            return Err(unsupported());
        };
        let result = match upstream {
            Upstream::Streaming(stream) => {
                let status = stream.response.status().as_u16();
                let headers = stream.response.headers().clone();
                let head = StreamHead {
                    status,
                    headers,
                    chunks: stream.body_stream(),
                };
                BedrockChatResult::Stream(frames::stream(inner, head, provider)?)
            }
            Upstream::Buffered(reply) => {
                let body = success(mapped_failure(inner, reply, provider))?.body;
                inner.buffered_result(body)?
            }
            Upstream::Anthropic(_) => return Err(unsupported()),
        };
        Ok(OperationResult::BedrockChat(result))
    }
}

// A Bedrock frame the relay forwards as it is; a typed failure becomes the SSE data frame that ends the stream.
#[must_use]
pub fn frame_bytes(frames: Frames) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    frames
        .map(|frame| match frame {
            Ok(bytes) => Ok(bytes),
            Err(failure) => {
                let text = serde_json::to_string(&failure.body).unwrap_or_else(|error| {
                    tracing::error!(%error, "could not encode a Bedrock stream failure");
                    String::new()
                });
                Ok(format!("data: {text}\n\n").into_bytes())
            }
        })
        .boxed()
}

pub(crate) mod failure;
pub mod stream_failure;

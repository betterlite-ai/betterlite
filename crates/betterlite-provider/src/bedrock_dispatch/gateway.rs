use super::transform::Inputs;
use super::{BedrockChat, BedrockChatPrepared, BedrockChatResult, Completion};
use super::{environment, frames, nova, reply, request, wire};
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
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::params::ParameterError;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use futures_util::FutureExt as _;
use http::HeaderMap;
use std::sync::{Mutex, PoisonError};
use std::{error::Error as Cause, io::Error, sync::Arc};
use std::{fmt, ptr};

#[derive(Clone)]
pub(crate) struct Prepared {
    pub(crate) completion: Completion,
    pub(crate) chat: ChatOperation,
    pub(crate) shared: Arc<AnthropicRuntime>,
    pub(crate) index: usize,
    // The signed plan and mapped JSON mode reach decode, which runs after execute returned.
    pub(crate) carried: Arc<Mutex<Carried>>,
}
#[derive(Default)]
pub(crate) struct Carried {
    pub(crate) plan: Option<Box<CallPlan>>,
    pub(crate) json_mode: Option<bool>,
}
impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bedrock")
            .field("completion", &self.completion)
            .finish_non_exhaustive()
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
pub(super) fn rejected<E>(error: E) -> OperationError where E: Cause + Send + Sync + 'static {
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
pub struct ServiceFailure {
    pub(super) status: u16,
    #[source]
    pub(super) cause: Error,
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
        let status = self.status;
        let payload = error_payload(status, &self.to_string());
        UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: payload.into_bytes(),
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
    fn prepare(
        &self,
        operation: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        let (chat, stream) = match operation.kind() {
            RequestKind::Chat(chat) => (chat, false),
            RequestKind::Stream(chat) => (chat, true),
            RequestKind::Embedding(_) | RequestKind::Other => return Err(unsupported()),
        };
        let (shared, runtime, index) = deployment.bedrock()?;
        let mut input = request::parameters(chat, deployment, stream, *self)?;
        request::configure(shared, runtime, index, &mut input)?;
        let mut completion = request::resolve(input, runtime, catalog)?;
        if *self == Self::Nova {
            return nova::prepare(chat, deployment, &completion);
        }
        environment::validate(&mut completion, runtime, index)?;
        if completion.tag == Tag::AgentCore {
            environment::agentcore(&mut completion, chat, deployment)?;
        }
        let prepared = Prepared {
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

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if *self == Self::Nova {
            return OpenAi.execute(client, prepared, deployment).await;
        }
        let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
            return Err(unsupported());
        };
        let (shared, runtime, index) = deployment.bedrock()?;
        if inner.index != index || !ptr::addr_eq(shared, inner.shared.as_ref()) {
            return Err(unavailable());
        }
        let inputs = Inputs {
            runtime,
            index,
            chat: &inner.chat,
            call: &inner.completion,
            deployment,
        };
        let signed = wire::request(shared, &inputs).await?;
        let request = wire::http(signed.request, deployment.timeout)?;
        let streaming = inputs.call.stream.0 && !signed.fake;
        let mut upstream = request.send(client, streaming).await?;
        let state = Carried {
            plan: signed.plan,
            json_mode: signed.json_mode,
        };
        if let Upstream::Buffered(raw) = &mut upstream
            && raw.status < 400
        {
            let data = serde_json::from_slice(&request.http.body).map_err(rejected)?;
            raw.body = reply::decode(&inputs, shared, raw, data, &state)
                .boxed()
                .await?;
        }
        *inner.carried.lock().unwrap_or_else(PoisonError::into_inner) = state;
        Ok(upstream)
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        if *self == Self::Nova {
            return OpenAi.decode(prepared, upstream);
        }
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
                BedrockChatResult::Stream(frames::stream(inner, head)?)
            }
            Upstream::Buffered(reply) => {
                let body = success(reply)?.body;
                if inner.completion.stream.0 {
                    BedrockChatResult::Stream(frames::fake(inner, &body)?)
                } else {
                    BedrockChatResult::Complete(body)
                }
            }
            Upstream::Anthropic(_) => return Err(unsupported()),
        };
        Ok(OperationResult::BedrockChat(result))
    }
}

#[derive(serde::Serialize)]
struct Envelope<'message> {
    error: ErrorBody<'message>,
}

#[derive(serde::Serialize)]
struct ErrorBody<'message> {
    message: &'message str,
    #[serde(rename = "type")]
    kind: &'static str,
    param: (),
    code: String,
}

// ProxyException.code is str(status): buffered and SSE errors both carry the status as text.
pub(super) fn error_payload(status: u16, message: &str) -> String {
    let error = ErrorBody {
        message,
        kind: openai_error_type_for(status),
        param: (),
        code: status.to_string(),
    };
    serde_json::to_string(&Envelope { error }).unwrap_or_default()
}

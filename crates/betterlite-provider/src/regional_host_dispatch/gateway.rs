use std::fmt;
use std::future::Future;
use std::io::Error as IoError;
use std::sync::Arc;

use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::dashscope_family::FamilyEnv;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::message_content::Message;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use serde_json::Error as JsonError;

use crate::hosted_platform_dispatch::call::{CompletionCall, EmbeddingCall};
use crate::hosted_platform_dispatch::handler::HandlerError;
use crate::operation::{OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::regional_host_dispatch::credentials;
use crate::regional_host_dispatch::error::DispatchError;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;

pub mod decode;
pub mod execute;
pub mod prepare;
pub mod runtime;
mod stream;
pub(crate) mod tests;

// LiteLLM's regional chat family, one member per slug main.py dispatches to an arm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Regional {
    Gigachat,
    Minimax,
    NlpCloud,
    Dashscope,
    Qwencloud,
    QwenAiPlatform,
    Ai21Chat,
    Modelscope,
    Tencent,
    Volcengine,
}

impl Regional {
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Gigachat => "gigachat",
            Self::Minimax => "minimax",
            Self::NlpCloud => "nlp_cloud",
            Self::Dashscope => "dashscope",
            Self::Qwencloud => "qwencloud",
            Self::QwenAiPlatform => "qwen_ai_platform",
            Self::Ai21Chat => "ai21_chat",
            Self::Modelscope => "modelscope",
            Self::Tencent => "tencent",
            Self::Volcengine => "volcengine",
        }
    }

    // The main.py arm whose key, base and header chains this member runs.
    pub(super) const fn tag(self) -> ChatConfigTag {
        match self {
            Self::Gigachat => ChatConfigTag::GigaChat,
            Self::Minimax => ChatConfigTag::MinimaxChat,
            Self::NlpCloud => ChatConfigTag::NlpCloud,
            Self::Dashscope => ChatConfigTag::DashScopeChat,
            Self::Qwencloud => ChatConfigTag::QwenCloudChat,
            Self::QwenAiPlatform => ChatConfigTag::QwenAiPlatformChat,
            Self::Ai21Chat => ChatConfigTag::Ai21Chat,
            Self::Modelscope => ChatConfigTag::ModelScopeChat,
            Self::Tencent => ChatConfigTag::TencentChat,
            Self::Volcengine => ChatConfigTag::VolcEngine,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RegionalPrepared {
    pub(super) call: Call,
    // The request the route sent, boxed so the prepared enum stays small; decode reads its stream options.
    pub(super) request: RegionalRequest,
    pub(super) stream: bool,
}

// The client request a prepared regional call answers; only a chat call's frames read it, and an embedding call has no frames.
#[derive(Clone)]
pub(super) enum RegionalRequest {
    Chat(Box<ChatRequest>),
    Embedding,
}

impl fmt::Debug for RegionalRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Chat(_) => f.write_str("Chat([REDACTED])"),
            Self::Embedding => f.write_str("Embedding"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum Call {
    Gigachat(Box<GigachatCall>),
    Minimax(Box<PreparedChat>),
    NlpCloud(Box<NlpCloudCall>),
    Compatible(Box<CompatibleCall>),
    Embedding(Box<EmbeddingGatewayCall>),
}

#[derive(Clone)]
pub(super) struct GigachatCall {
    text_headers: Option<Arc<TextHeaders>>,
    pub(super) call: CompletionCall,
}

impl fmt::Debug for GigachatCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GigachatCall")
            .field("model", &self.call.model)
            .field("api_base", &self.call.api_base)
            .field("headers", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

// The NLP Cloud request the arm built, with the model and messages its stream and its logger read.
#[derive(Debug, Clone)]
pub(super) struct NlpCloudCall {
    pub(super) chat: PreparedChat,
    pub(super) model: String,
    pub(super) messages: Vec<Message>,
}

// One of the seven OpenAI-compatible arms' requests, with the model and messages its logger reads.
#[derive(Debug, Clone)]
pub(super) struct CompatibleCall {
    pub(super) chat: PreparedChat,
    pub(super) model: String,
    pub(super) messages: Vec<Message>,
}

// An embedding arm's resolved chain; the provider's own port builds its URL, headers and body at send time.
#[derive(Debug, Clone)]
pub(super) struct EmbeddingGatewayCall {
    pub(super) regional: Regional,
    pub(super) call: EmbeddingCall,
}

// The one shape a regional stream answers: GigaChat's native SSE rebuilt as LiteLLM frames.
pub enum RegionalResult {
    Stream(BoxStream<'static, Result<Vec<u8>, HttpError>>),
}

impl Adapter for Regional {
    const NAME: &'static str = "regional";

    // The ten slugs main.py sends to a regional arm; Provider::from_slug asks this before the other families.
    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "gigachat" => Some(Self::Gigachat),
            "minimax" => Some(Self::Minimax),
            "nlp_cloud" => Some(Self::NlpCloud),
            "dashscope" => Some(Self::Dashscope),
            "qwencloud" => Some(Self::Qwencloud),
            "qwen_ai_platform" => Some(Self::QwenAiPlatform),
            "ai21_chat" => Some(Self::Ai21Chat),
            "modelscope" => Some(Self::Modelscope),
            "tencent" => Some(Self::Tencent),
            "volcengine" => Some(Self::Volcengine),
            _other => None,
        }
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        prepare::prepare(*self, request, deployment, catalog)
    }

    // MiniMax and NLP Cloud chat and the Volcengine and DashScope family embeddings read their provider variables here; with no gateway runtime nothing is read
    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        credentials::stage(*self, request, deployment).await
    }

    fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> impl Future<Output = Result<Upstream, OperationError>> + Send {
        execute::execute(client, prepared, deployment)
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        decode::decode(prepared, upstream)
    }
}

pub(super) fn unavailable(regional: Regional) -> OperationError {
    OperationError::UnavailableAdapter {
        provider: regional.slug().to_owned(),
    }
}

// A failure LiteLLM raises as a 500 before or after the call, kept in the encode variant OperationError has.
pub(super) fn failure(message: String) -> OperationError {
    OperationError::Encode {
        source: JsonError::io(IoError::other(message)),
    }
}

// The arm's own failure, mapped onto the errors the chat route renders; the capture never raises one.
pub(super) fn dispatch_error(error: DispatchError) -> OperationError {
    match error {
        DispatchError::Handler(HandlerError::Upstream { status_code }) => {
            provider_error(status_code, HeaderMap::new(), Vec::new())
        }
        DispatchError::Handler(HandlerError::EmptyReply) => {
            failure(String::from("the provider reply holds no choice"))
        }
        DispatchError::MissingKey { message } => failure(message.to_owned()),
        DispatchError::Speech(_speech) => OperationError::UnsupportedOperation {
            provider: String::from("regional"),
            operation: String::from("speech"),
        },
        DispatchError::Encode { source } => OperationError::Encode { source },
    }
}

pub(super) fn provider_error(status: u16, headers: HeaderMap, body: Vec<u8>) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers,
            body,
        }),
    }
}

// The gateway resolves no base or key from the environment: the deployment already carries get_llm_provider's values.
pub(super) const fn empty_family_env() -> FamilyEnv {
    FamilyEnv {
        base: None,
        brand_key: None,
        fallback_key: None,
        rerank_base: None,
        image_base: None,
    }
}

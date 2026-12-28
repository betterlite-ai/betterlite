use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use futures_util::stream::BoxStream;

use crate::compatible_embedding_call::credentials;
use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;

pub mod call;
pub mod chat;
pub mod context;
pub mod embedding;
pub mod error;
pub mod gateway;
pub mod handler;
pub mod lemonade;
pub mod logging;
pub mod native;
pub mod ollama_models;
pub mod runtime;
mod tests;

// The twelve local servers the self-hosted slugs name; the slug is the provider name LiteLLM registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelfHosted {
    #[default]
    HostedVllm,
    Vllm,
    Oobabooga,
    Lemonade,
    DockerModelRunner,
    Llamafile,
    LmStudio,
    Xinference,
    Ollama,
    OllamaChat,
    Triton,
    Petals,
}

impl SelfHosted {
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::HostedVllm => "hosted_vllm",
            Self::Vllm => "vllm",
            Self::Oobabooga => "oobabooga",
            Self::Lemonade => "lemonade",
            Self::DockerModelRunner => "docker_model_runner",
            Self::Llamafile => "llamafile",
            Self::LmStudio => "lm_studio",
            Self::Xinference => "xinference",
            Self::Ollama => "ollama",
            Self::OllamaChat => "ollama_chat",
            Self::Triton => "triton",
            Self::Petals => "petals",
        }
    }

    // The members whose request and reply transforms B10234 runs itself, beside the OpenAI-wire ones.
    #[must_use]
    pub const fn is_native(self) -> bool {
        matches!(
            self,
            Self::Ollama | Self::OllamaChat | Self::Triton | Self::Petals
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelfHostedRequest;

// The native members' one answer shape: the OpenAI frames their route relays.
pub enum SelfHostedResult {
    Stream(BoxStream<'static, Result<Vec<u8>, HttpError>>),
}

// The ready values execute sends: the shared embedding's B8157 call, or one native member's request.
#[derive(Debug, Clone)]
pub enum SelfHostedPrepared {
    Shared(Box<gateway::SharedCall>),
    Native(native::NativeCall),
}

impl Adapter for SelfHosted {
    const NAME: &'static str = "self_hosted";

    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "hosted_vllm" => Some(Self::HostedVllm),
            "vllm" => Some(Self::Vllm),
            "oobabooga" => Some(Self::Oobabooga),
            "lemonade" => Some(Self::Lemonade),
            "docker_model_runner" => Some(Self::DockerModelRunner),
            "llamafile" => Some(Self::Llamafile),
            "lm_studio" => Some(Self::LmStudio),
            "xinference" => Some(Self::Xinference),
            "ollama" => Some(Self::Ollama),
            "ollama_chat" => Some(Self::OllamaChat),
            "triton" => Some(Self::Triton),
            "petals" => Some(Self::Petals),
            _ => None,
        }
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        gateway::prepare(*self, request, deployment, catalog)
    }

    // the llamafile and lm_studio embeddings read OPENAI_LIKE_API_BASE and OPENAI_LIKE_API_KEY here; every other member and request reads nothing
    async fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> Result<(), OperationError> {
        let shared = matches!(self, Self::Llamafile | Self::LmStudio);
        if shared && matches!(request.kind(), RequestKind::Embedding(_)) {
            return credentials::stage(deployment).await;
        }
        Ok(())
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        gateway::execute(client, prepared, deployment).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        gateway::decode(*self, prepared, upstream)
    }
}

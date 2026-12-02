use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::operation::{OperationError, OperationRequest, OperationResult};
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
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelfHostedRequest;

#[derive(Debug)]
pub struct SelfHostedResult;

// The shared embedding's ready values, which execute turns into the B8157 call and sends.
#[derive(Debug, Clone)]
pub struct SelfHostedPrepared(pub(super) gateway::SharedCall);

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

use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::hosted_platform_keys::Settings as SectionSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::Json;

use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::provider::credentials::{Passed, Purpose};
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::credentials;

mod chat;
mod chat_call;
mod chat_headers;
mod embedding;
mod params;
mod reply;
mod stream;
mod tests;

// The six platforms main.py serves through its hosted chat and embedding arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedPlatform {
    FireworksAi,
    TogetherAi,
    Groq,
    Cloudflare,
    Perplexity,
    NvidiaNim,
}

// A platform's wire slug and public host, the one place either is written; Cloudflare builds its host from the account id.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostedEndpoint {
    pub(crate) slug: &'static str,
    pub(crate) base: Option<&'static str>,
}

impl HostedPlatform {
    #[must_use]
    pub(crate) const fn endpoint(self) -> HostedEndpoint {
        match self {
            Self::FireworksAi => HostedEndpoint {
                slug: "fireworks_ai",
                base: Some("https://api.fireworks.ai/inference/v1"),
            },
            Self::TogetherAi => HostedEndpoint {
                slug: "together_ai",
                base: Some("https://api.together.ai/v1"),
            },
            Self::Groq => HostedEndpoint {
                slug: "groq",
                base: Some("https://api.groq.com/openai/v1"),
            },
            Self::Cloudflare => HostedEndpoint {
                slug: "cloudflare",
                base: None,
            },
            Self::Perplexity => HostedEndpoint {
                slug: "perplexity",
                base: Some("https://api.perplexity.ai"),
            },
            Self::NvidiaNim => HostedEndpoint {
                slug: "nvidia_nim",
                base: Some("https://integrate.api.nvidia.com/v1"),
            },
        }
    }
}

// what RegionalRuntime keeps for the hosted arms: the key section, the handler flag and the one cost map
#[derive(Debug, Clone)]
pub struct HostedSettings {
    pub keys: SectionSettings,
    pub experimental_handler: bool,
    pub catalog: Arc<ModelCatalog>,
    // LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT, read by embedding()'s OpenAI branch
    pub embedding_format: Option<String>,
}

// The prepared hosted call: the HTTP request, the platform, and what only decode still reads.
#[derive(Debug, Clone)]
pub struct HostedPlatformPrepared {
    pub(crate) chat: PreparedChat,
    pub(crate) platform: HostedPlatform,
    // the deployment's model, which the stream frames name in every chunk
    pub(crate) model: String,
    pub(crate) stream: bool,
    pub(crate) answer: HostedAnswer,
    pub(crate) experimental_handler: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum HostedAnswer {
    Chat {
        request: Box<ChatRequest>,
        tools: Option<Json>,
    },
    Embedding,
}

impl Adapter for HostedPlatform {
    const NAME: &'static str = "hosted_platform";

    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "fireworks_ai" => Some(Self::FireworksAi),
            "together_ai" => Some(Self::TogetherAi),
            "groq" => Some(Self::Groq),
            "cloudflare" => Some(Self::Cloudflare),
            "perplexity" => Some(Self::Perplexity),
            "nvidia_nim" => Some(Self::NvidiaNim),
            _other => None,
        }
    }

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        match request.kind() {
            RequestKind::Chat(operation) => {
                chat::prepare(*self, operation, deployment, catalog, false)
            }
            RequestKind::Stream(operation) => {
                chat::prepare(*self, operation, deployment, catalog, true)
            }
            RequestKind::Embedding(operation) => embedding::prepare(*self, operation, deployment),
            RequestKind::Other => Err(unsupported(*self)),
        }
    }

    // Groq and Cloudflare chat and the Fireworks embedding read their provider variables here; with no gateway runtime nothing is read and prepare answers unavailable
    fn credentials<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
    ) -> impl Future<Output = Result<(), OperationError>> + Send + 'call {
        async move {
            let purpose = match request.kind() {
                RequestKind::Chat(_) | RequestKind::Stream(_) => Purpose::Chat,
                RequestKind::Embedding(_) => Purpose::Embedding,
                RequestKind::Other => return Ok(()),
            };
            let Some(runtime) = deployment.regional.clone() else {
                return Ok(());
            };
            let passed = Passed::from(&*deployment);
            let resolved = credentials::resolve(
                *self,
                purpose,
                passed,
                &runtime.hosted.keys,
                &runtime.secrets,
            )
            .await?;
            resolved.apply(deployment);
            Ok(())
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        if let PreparedRequest::HostedPlatform(sent) = prepared {
            sent.chat.send(client, sent.stream).await
        } else if let PreparedRequest::Embedding(chat) = prepared {
            chat.send(client, false).await
        } else {
            Err(unsupported(*self))
        }
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        let PreparedRequest::HostedPlatform(sent) = prepared else {
            // Perplexity embeddings also work without the gateway runtime.
            if let PreparedRequest::Embedding(_) = prepared {
                return super::perplexity::adapter::decode_embedding(prepared, upstream);
            }
            return Err(unsupported(*self));
        };
        match (&sent.answer, upstream) {
            (HostedAnswer::Embedding, response) => embedding::decode(sent, response),
            (HostedAnswer::Chat { .. }, Upstream::Buffered(response)) => {
                reply::decode(sent, response)
            }
            (HostedAnswer::Chat { request, .. }, Upstream::Streaming(response)) => {
                Ok(stream::answer(sent, request, response))
            }
            (HostedAnswer::Chat { .. }, Upstream::Anthropic(_response)) => Err(unsupported(*self)),
        }
    }
}

pub(super) fn unsupported(platform: HostedPlatform) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: platform.endpoint().slug.to_owned(),
        operation: String::from("provider endpoint"),
    }
}

pub(super) fn unavailable(platform: HostedPlatform) -> OperationError {
    OperationError::UnavailableAdapter {
        provider: platform.endpoint().slug.to_owned(),
    }
}

// Every request but a Perplexity embedding needs the gateway runtime the proxy sets on the deployment.
pub(super) fn runtime_for(
    platform: HostedPlatform,
    deployment: &Deployment,
) -> Result<&RegionalRuntime, OperationError> {
    deployment
        .regional
        .as_deref()
        .ok_or_else(|| unavailable(platform))
}

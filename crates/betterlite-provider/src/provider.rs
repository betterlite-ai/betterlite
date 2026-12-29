use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::chat::provider_error::ErrorBodyKind;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::aiohttp_openai_dispatch::AiohttpOpenAi;
use crate::anthropic_dispatch::Anthropic;
use crate::anthropic_dispatch::base::Surface;
use crate::azure_dispatch::Azure;
use crate::azure_dispatch::call::{AdapterComposition, Composition};
use crate::bedrock_dispatch::BedrockChat;
use crate::bedrock_dispatch_contract::Bedrock;
use crate::compatible_providers::Compatible;
use crate::embedding_rerank_providers::EmbeddingRerank;
use crate::foundry_dispatch::AzureAi;
use crate::gateway_provider_dispatch::adapter::EdenAi;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::legacy_dispatch::Legacy;
use crate::openai_dispatch::OpenAi;
use crate::operation::{OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::regional_host_dispatch::gateway::Regional;
use crate::self_hosted_dispatch::SelfHosted;
use crate::studio_dispatch::Gemini;
use crate::vertex_dispatch::VertexAi;
use crate::xai_mistral::{XAI_MISTRAL_SLUGS, XaiMistral};

pub mod credentials;
pub mod embedding;
pub mod media_providers;
pub mod speech_providers;
pub mod subscription;

use self::media_providers::MediaProviders;
use self::speech_providers::SpeechProviders;
use self::subscription::Subscription;

#[derive(Debug, Clone, PartialEq, Eq)]
#[repr(align(8))] // the Box is the enum's only pointer; 8-byte variant layouts satisfy variant_size_differences without boxing the one-byte adapters
pub enum Provider {
    OpenAi(OpenAi),
    EdenAi(EdenAi),
    AiohttpOpenAi(AiohttpOpenAi),
    Azure(Box<Azure>),
    AzureAi(AzureAi),
    Anthropic(Anthropic),
    Bedrock(Bedrock),
    BedrockChat(BedrockChat),
    VertexAi(VertexAi),
    Gemini(Gemini),
    XaiMistral(XaiMistral),
    EmbeddingRerank(EmbeddingRerank),
    Compatible(Compatible),
    Legacy(Legacy),
    SelfHosted(SelfHosted),
    Subscription(Subscription),
    MediaProviders(MediaProviders),
    SpeechProviders(SpeechProviders),
    HostedPlatform(HostedPlatform),
    Regional(Regional),
}

// The stages every provider answers; a stub keeps these defaults until its owner overrides them in its own module
pub trait Adapter {
    const NAME: &'static str;

    // a family task answers its own slugs here, so it never edits from_slug in provider.rs
    #[must_use]
    fn from_slug(_slug: &str) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    fn prepare(
        &self,
        _request: &OperationRequest,
        _deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        Err(OperationError::UnavailableAdapter {
            provider: Self::NAME.to_owned(),
        })
    }

    // a family whose arms read provider variables answers them here through LiveSecrets, into the call's own deployment
    fn credentials<'call>(
        &'call self,
        _request: &'call OperationRequest,
        _deployment: &'call mut Deployment,
    ) -> impl Future<Output = Result<(), OperationError>> + Send + 'call {
        ready(Ok(()))
    }

    fn execute(
        &self,
        _client: &ProxiedClient,
        _prepared: &PreparedRequest,
        _deployment: &Deployment,
    ) -> impl Future<Output = Result<Upstream, OperationError>> + Send {
        ready(Err(OperationError::UnavailableAdapter {
            provider: Self::NAME.to_owned(),
        }))
    }

    fn decode(
        &self,
        _prepared: &PreparedRequest,
        _upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        Err(OperationError::UnavailableAdapter {
            provider: Self::NAME.to_owned(),
        })
    }
}

// each stage matches the variants named once below, so a variant left out of that list fails to compile
macro_rules! dispatch_to_adapters {
    ($($variant:ident),+ $(,)?) => {
        impl Provider {
            #[must_use]
            pub const fn name(&self) -> &'static str {
                match self {
                    $(Self::$variant(_) => <$variant as Adapter>::NAME,)+
                }
            }

            pub fn prepare(
                &self,
                request: &OperationRequest,
                deployment: &Deployment,
                catalog: &CatalogCapabilities,
            ) -> Result<PreparedRequest, OperationError> {
                match self {
                    $(Self::$variant(adapter) => adapter.prepare(request, deployment, catalog),)+
                }
            }

            #[must_use]
            pub fn credentials<'call>(
                &'call self,
                request: &'call OperationRequest,
                deployment: &'call mut Deployment,
            ) -> Pin<Box<dyn Future<Output = Result<(), OperationError>> + Send + 'call>> {
                match self {
                    $(Self::$variant(adapter) => Box::pin(adapter.credentials(request, deployment)),)+
                }
            }

            #[must_use]
            pub fn execute<'call>(
                &'call self,
                client: &'call ProxiedClient,
                prepared: &'call PreparedRequest,
                deployment: &'call Deployment,
            ) -> Pin<Box<dyn Future<Output = Result<Upstream, OperationError>> + Send + 'call>> {
                match self {
                    $(Self::$variant(adapter) => Box::pin(adapter.execute(client, prepared, deployment)),)+
                }
            }

            pub fn decode(
                &self,
                prepared: &PreparedRequest,
                upstream: Upstream,
            ) -> Result<OperationResult, OperationError> {
                match self {
                    $(Self::$variant(adapter) => adapter.decode(prepared, upstream),)+
                }
            }
        }
    };
}

impl Provider {
    // The slug the resolver read: an OpenAI deployment is openai, and every other one is the prefix custom_llm_provider put on the model.
    #[must_use]
    pub fn slug(deployment: &ChatDeployment) -> &str {
        match &deployment.provider {
            DeploymentProvider::OpenAi { .. } => "openai",
            DeploymentProvider::Unsupported { model } => model
                .split_once('/')
                .map_or(model.as_str(), |(slug, _model)| slug),
        }
    }

    // llm_http_handler builds a native xAI or Mistral failure with get_error_class, which keeps no provider body
    #[must_use]
    pub fn error_body(deployment: &ChatDeployment) -> ErrorBodyKind {
        if XAI_MISTRAL_SLUGS.contains(&Self::slug(deployment)) {
            ErrorBodyKind::MessageOnly
        } else {
            ErrorBodyKind::Structured
        }
    }

    // The model the resolver keeps carries the slug that picks aiohttp or a stub; OpenAI is named by the resolver itself
    pub fn from_deployment(
        deployment: &ChatDeployment,
        composition: &Arc<Composition>,
    ) -> Result<Self, OperationError> {
        match &deployment.provider {
            DeploymentProvider::OpenAi { .. } => Ok(Self::OpenAi(OpenAi)),
            DeploymentProvider::Unsupported { .. } => {
                Self::from_slug(Self::slug(deployment), composition)
            }
        }
    }

    // the caller owns the one Azure composition, so the adapter reads no environment of its own
    pub(crate) fn from_slug(
        slug: &str,
        composition: &Arc<Composition>,
    ) -> Result<Self, OperationError> {
        match slug {
            "openai" => Ok(Self::OpenAi(OpenAi)),
            "edenai" => Ok(Self::EdenAi(EdenAi)),
            "aiohttp_openai" => Ok(Self::AiohttpOpenAi(AiohttpOpenAi)),
            "azure" | "azure_text" => Ok(Self::Azure(Box::new(Azure {
                composition: AdapterComposition(Arc::clone(composition)),
            }))),
            "azure_ai" => Ok(Self::AzureAi(AzureAi {
                composition: AdapterComposition(Arc::clone(composition)),
            })),
            "anthropic" => Ok(Self::Anthropic(Anthropic {
                surface: Surface::Messages,
            })),
            "anthropic_text" => Ok(Self::Anthropic(Anthropic {
                surface: Surface::Legacy,
            })),
            "bedrock" => Ok(Self::BedrockChat(BedrockChat::Runtime)),
            "bedrock_mantle" => Ok(Self::BedrockChat(BedrockChat::Mantle)),
            "amazon_nova" => Ok(Self::BedrockChat(BedrockChat::Nova)),
            "vertex_ai" | "vertex_ai_beta" => Ok(Self::VertexAi(VertexAi)),
            "gemini" => Ok(Self::Gemini(Gemini)),
            native if XAI_MISTRAL_SLUGS.contains(&native) => Ok(Self::XaiMistral(XaiMistral)),
            "litellm_proxy" => Ok(Self::Legacy(Legacy::LitellmProxy)),
            "aleph_alpha" => Ok(Self::Legacy(Legacy::AlephAlpha)),
            "custom" => Ok(Self::Legacy(Legacy::Custom)),
            other => Regional::from_slug(other)
                .map(Self::Regional)
                .or_else(|| EmbeddingRerank::from_slug(other).map(Self::EmbeddingRerank))
                .or_else(|| Compatible::from_slug(other).map(Self::Compatible))
                .or_else(|| SelfHosted::from_slug(other).map(Self::SelfHosted))
                .or_else(|| Subscription::from_slug(other).map(Self::Subscription))
                .or_else(|| MediaProviders::from_slug(other).map(Self::MediaProviders))
                .or_else(|| SpeechProviders::from_slug(other).map(Self::SpeechProviders))
                .or_else(|| HostedPlatform::from_slug(other).map(Self::HostedPlatform))
                .ok_or_else(|| OperationError::UnavailableAdapter {
                    provider: other.to_owned(),
                }),
        }
    }
}

dispatch_to_adapters!(
    OpenAi,
    EdenAi,
    AiohttpOpenAi,
    Azure,
    AzureAi,
    Anthropic,
    Bedrock,
    BedrockChat,
    VertexAi,
    Gemini,
    XaiMistral,
    EmbeddingRerank,
    Compatible,
    Legacy,
    SelfHosted,
    Subscription,
    MediaProviders,
    SpeechProviders,
    HostedPlatform,
    Regional,
);

mod tests;

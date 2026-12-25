use betterlite_config::sections::regional_host_keys::Settings as SectionSettings;
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_context::resource_config_selection::responses::ResponsesConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::dashscope_family::{self, DashscopeFamily, FamilyEnv};
use betterlite_openai::dashscope_image::DashscopeImageConfig;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::volcengine_responses::error::VolcengineResponsesError;
use betterlite_openai::volcengine_responses::request::{
    BaseSources, KeySources, get_complete_url as volcengine_url,
    validate_environment as volcengine_headers,
};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::dashscope_common::chat_shaped_rerank_base;
use crate::dashscope_rerank::DashscopeRerankConfig;
use error::RerankReadError;

pub mod error;

const DASHSCOPE_KEY: &str = "DASHSCOPE_API_KEY";

const FAMILIES: [(ProviderId, DashscopeFamily); 3] = [
    (ProviderId::Dashscope, DashscopeFamily::Dashscope),
    (ProviderId::Qwencloud, DashscopeFamily::QwenCloud),
    (ProviderId::QwenAiPlatform, DashscopeFamily::QwenAiPlatform),
];

// B2230 and B5360 name one of the three brands by the provider that was called
fn family(provider: ProviderId) -> Option<DashscopeFamily> {
    FAMILIES
        .iter()
        .find_map(|row| (row.0 == provider).then_some(row.1))
}

// the image config B5360's tag names: B8172's for the three brands, B8174's for ModelScope
#[derive(Debug, Clone)]
pub enum RegionalImageConfig {
    DashscopeFamily(DashscopeImageConfig),
    ModelScope(ModelscopeImageConfig),
}

// B8174's ModelScope image config: the two environment values its request functions take
#[derive(Debug, Clone, Default)]
pub struct ModelscopeImageConfig {
    pub environment_base: Option<String>,
    pub environment_key: Option<SecretString>,
}

// the two image configs B5360's tags name here; every other tag's config has its own owner
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionalImageKind {
    Family(DashscopeFamily),
    ModelScope,
}

// the names a config reads with get_secret_str at the call: its key chain in order, then its base
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSecretNames {
    pub keys: &'static [&'static str],
    pub base: &'static str,
}

// what the call's own reads answered: the first key set in the chain and the base, None when unread or unset
#[derive(Debug, Clone, Default)]
pub struct ImageSecretAnswers {
    pub key: Option<SecretString>,
    pub base: Option<String>,
}

#[rustfmt::skip]
#[must_use]
pub fn image_kind(tag: &ImageGenerationConfigTag) -> Option<RegionalImageKind> {
    match tag {
        ImageGenerationConfigTag::DashscopeFamily(name) => family(name.parse::<ProviderId>().ok()?).map(RegionalImageKind::Family),
        ImageGenerationConfigTag::ModelScope(_model) => Some(RegionalImageKind::ModelScope),
        ImageGenerationConfigTag::OpenAi(_) | ImageGenerationConfigTag::Azure(_) | ImageGenerationConfigTag::AzureAi(_) | ImageGenerationConfigTag::Xinference(_) | ImageGenerationConfigTag::Recraft(_) | ImageGenerationConfigTag::Aiml(_) | ImageGenerationConfigTag::CometApi(_) | ImageGenerationConfigTag::Gemini(_) | ImageGenerationConfigTag::LiteLlmProxy | ImageGenerationConfigTag::FalAi(_) | ImageGenerationConfigTag::Stability(_) | ImageGenerationConfigTag::RunwayMl(_) | ImageGenerationConfigTag::BlackForestLabs(_) | ImageGenerationConfigTag::VertexAi(_) | ImageGenerationConfigTag::OpenRouter(_) | ImageGenerationConfigTag::EdenAi => None,
    }
}

// the names B8171's brands read at the call: their own key, if they have one, and their rerank base
const fn rerank_names(brand: DashscopeFamily) -> (Option<&'static str>, &'static str) {
    match brand {
        DashscopeFamily::Dashscope => (None, "DASHSCOPE_API_BASE_RERANK"),
        DashscopeFamily::QwenCloud => (Some("QWENCLOUD_API_KEY"), "QWENCLOUD_API_BASE_RERANK"),
        DashscopeFamily::QwenAiPlatform => (
            Some("QWEN_AI_PLATFORM_API_KEY"),
            "QWEN_AI_PLATFORM_API_BASE_RERANK",
        ),
    }
}

impl RegionalImageKind {
    // a brand reads its own key before DASHSCOPE_API_KEY, and each config reads its own image base
    #[must_use]
    pub const fn secret_names(self) -> ImageSecretNames {
        match self {
            Self::Family(DashscopeFamily::Dashscope) => ImageSecretNames {
                keys: &["DASHSCOPE_API_KEY"],
                base: "DASHSCOPE_API_BASE_IMAGE",
            },
            Self::Family(DashscopeFamily::QwenCloud) => ImageSecretNames {
                keys: &["QWENCLOUD_API_KEY", "DASHSCOPE_API_KEY"],
                base: "QWENCLOUD_API_BASE_IMAGE",
            },
            Self::Family(DashscopeFamily::QwenAiPlatform) => ImageSecretNames {
                keys: &["QWEN_AI_PLATFORM_API_KEY", "DASHSCOPE_API_KEY"],
                base: "QWEN_AI_PLATFORM_API_BASE_IMAGE",
            },
            Self::ModelScope => ImageSecretNames {
                keys: &["MODELSCOPE_API_KEY"],
                base: "MODELSCOPE_API_BASE",
            },
        }
    }

    // the chain's first key stands where the brand config reads its own key or the DashScope one
    #[must_use]
    pub fn config(self, answers: ImageSecretAnswers) -> RegionalImageConfig {
        match self {
            Self::Family(brand) => {
                let environment = FamilyEnv {
                    base: None,
                    brand_key: None,
                    fallback_key: answers.key,
                    rerank_base: None,
                    image_base: answers.base,
                };
                RegionalImageConfig::DashscopeFamily(dashscope_family::image_config(
                    brand,
                    &environment,
                ))
            }
            Self::ModelScope => RegionalImageConfig::ModelScope(ModelscopeImageConfig {
                environment_base: answers.base,
                environment_key: answers.key,
            }),
        }
    }
}

// B8171's rerank config for the three brands over the environment their names answered
#[must_use]
pub fn family_rerank_config(
    provider: ProviderId,
    env: &FamilyEnv,
) -> Option<DashscopeRerankConfig> {
    let config = dashscope_family::rerank_config(family(provider)?, env);
    Some(DashscopeRerankConfig {
        identity: config.identity,
        rerank_env_value: config.settings.env_value,
        default_rerank_url: config.settings.default_rerank_url,
    })
}

// validate_environment reads the key chain before get_complete_url reads the base, each name only where the chain reaches it
pub async fn rerank_config(
    provider: ProviderId,
    api_key: Option<&SecretString>,
    api_base: Option<&str>,
    secrets: &LiveSecrets,
) -> Result<Option<DashscopeRerankConfig>, RerankReadError> {
    let Some(brand) = family(provider) else {
        return Ok(None);
    };
    let (brand_name, base_name) = rerank_names(brand);
    // DashScope keeps any key it was handed (`is not None`), while the brands' `or` passes an empty one on
    let given = match brand_name {
        None => api_key.is_some(),
        Some(_) => api_key.is_some_and(|key| !key.expose_secret().is_empty()),
    };
    let mut env = FamilyEnv {
        base: None,
        brand_key: None,
        fallback_key: None,
        rerank_base: None,
        image_base: None,
    };
    if !given && let Some(name) = brand_name {
        env.brand_key = read_name(secrets, name).await?;
    }
    if !given && env.brand_key.is_none() {
        env.fallback_key = read_name(secrets, DASHSCOPE_KEY).await?;
    }
    // a missing key raises before the URL is built, and a base that is not chat-shaped is kept without a read
    let keyed = given || env.brand_key.is_some() || env.fallback_key.is_some();
    if keyed && (api_base.is_none() || chat_shaped_rerank_base(api_base).is_some()) {
        env.rerank_base = read_name(secrets, base_name)
            .await?
            .map(|base| base.expose_secret().to_owned());
    }
    Ok(family_rerank_config(provider, &env))
}

async fn read_name(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<SecretString>, RerankReadError> {
    secrets
        .secret_str(name)
        .await
        .map_err(|source| RerankReadError::Lookup { name, source })
}

// B8176's config for the Responses selection: Volcengine's tag is the only one it answers
pub struct VolcengineResponsesConfig<'settings> {
    settings: &'settings SectionSettings,
}

#[rustfmt::skip]
#[must_use]
pub const fn responses_config<'settings>(tag: &ResponsesConfigTag, settings: &'settings SectionSettings) -> Option<VolcengineResponsesConfig<'settings>> {
    match tag {
        ResponsesConfigTag::VolcEngine => Some(VolcengineResponsesConfig { settings }),
        ResponsesConfigTag::OpenAi | ResponsesConfigTag::AzureOSeries | ResponsesConfigTag::Azure | ResponsesConfigTag::AzureAi | ResponsesConfigTag::Xai | ResponsesConfigTag::Sail | ResponsesConfigTag::GithubCopilot | ResponsesConfigTag::ChatGpt | ResponsesConfigTag::LiteLlmProxy | ResponsesConfigTag::Manus | ResponsesConfigTag::Perplexity | ResponsesConfigTag::Databricks | ResponsesConfigTag::OpenRouter | ResponsesConfigTag::HostedVllm | ResponsesConfigTag::FireworksAi | ResponsesConfigTag::EdenAi | ResponsesConfigTag::Bedrock(_) | ResponsesConfigTag::BedrockMantle(_) => None,
    }
}

impl VolcengineResponsesConfig<'_> {
    // B8176's key chain over the regional settings: the request's, the global, ARK_API_KEY, then VOLCENGINE_API_KEY
    pub fn validate_environment(
        &self,
        headers: &Headers,
        request_key: Option<&SecretString>,
    ) -> Result<Headers, VolcengineResponsesError> {
        let environment = &self.settings.environment;
        volcengine_headers(
            headers,
            KeySources {
                litellm_params: request_key,
                global: self.settings.api_key.as_ref(),
                ark: environment.ark_api_key.as_ref(),
                volcengine: environment.volcengine_api_key.as_ref(),
            },
        )
    }

    // B8176's base chain: the request's, the global, VOLCENGINE_API_BASE, then ARK_API_BASE
    #[must_use]
    pub fn complete_url(&self, api_base: Option<&str>) -> String {
        let environment = &self.settings.environment;
        volcengine_url(BaseSources {
            api_base,
            global: self.settings.api_base.as_deref(),
            volcengine: environment.volcengine_api_base.as_deref(),
            ark: environment.ark_api_base.as_deref(),
        })
    }
}

use betterlite_config::sections::regional_host_keys::Settings as SectionSettings;
use betterlite_context::media_config_selection::image_generation::ImageGenerationConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::dashscope_family::{self, DashscopeFamily, FamilyEnv};
use betterlite_openai::dashscope_image::DashscopeImageConfig;
use secrecy::SecretString;

use crate::dashscope_rerank::DashscopeRerankConfig;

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

// the environment the brand's B8171 and B8172 configs read, in the fields those parts take
#[rustfmt::skip]
fn family_env(brand: DashscopeFamily, settings: &SectionSettings) -> FamilyEnv {
    let environment = &settings.environment;
    let (base, brand_key, rerank_base, image_base) = match brand {
        DashscopeFamily::Dashscope => (&environment.dashscope_base, None, &environment.dashscope_rerank_base, &environment.dashscope_image_base),
        DashscopeFamily::QwenCloud => (&environment.qwencloud_base, environment.qwencloud_key.as_ref(), &environment.qwencloud_rerank_base, &environment.qwencloud_image_base),
        DashscopeFamily::QwenAiPlatform => (&environment.qwen_ai_platform_base, environment.qwen_ai_platform_key.as_ref(), &environment.qwen_ai_platform_rerank_base, &environment.qwen_ai_platform_image_base),
    };
    FamilyEnv {
        base: base.clone(),
        brand_key: brand_key.cloned(),
        fallback_key: environment.dashscope_api_key.clone(),
        rerank_base: rerank_base.clone(),
        image_base: image_base.clone(),
    }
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

#[rustfmt::skip]
#[must_use]
pub fn image_config(tag: &ImageGenerationConfigTag, settings: &SectionSettings) -> Option<RegionalImageConfig> {
    match tag {
        ImageGenerationConfigTag::DashscopeFamily(name) => {
            let brand = family(name.parse::<ProviderId>().ok()?)?;
            Some(RegionalImageConfig::DashscopeFamily(dashscope_family::image_config(brand, &family_env(brand, settings))))
        }
        ImageGenerationConfigTag::ModelScope(_model) => Some(RegionalImageConfig::ModelScope(ModelscopeImageConfig {
            environment_base: settings.environment.modelscope_api_base.clone(),
            environment_key: settings.environment.modelscope_api_key.clone(),
        })),
        ImageGenerationConfigTag::OpenAi(_) | ImageGenerationConfigTag::Azure(_) | ImageGenerationConfigTag::AzureAi(_) | ImageGenerationConfigTag::Xinference(_) | ImageGenerationConfigTag::Recraft(_) | ImageGenerationConfigTag::Aiml(_) | ImageGenerationConfigTag::CometApi(_) | ImageGenerationConfigTag::Gemini(_) | ImageGenerationConfigTag::LiteLlmProxy | ImageGenerationConfigTag::FalAi(_) | ImageGenerationConfigTag::Stability(_) | ImageGenerationConfigTag::RunwayMl(_) | ImageGenerationConfigTag::BlackForestLabs(_) | ImageGenerationConfigTag::VertexAi(_) | ImageGenerationConfigTag::OpenRouter(_) | ImageGenerationConfigTag::EdenAi => None,
    }
}

// B8171's rerank config for the three brands, from the provider the rerank selection named
#[must_use]
pub fn rerank_config(
    provider: ProviderId,
    settings: &SectionSettings,
) -> Option<DashscopeRerankConfig> {
    let brand = family(provider)?;
    let config = dashscope_family::rerank_config(brand, &family_env(brand, settings));
    Some(DashscopeRerankConfig {
        identity: config.identity,
        rerank_env_value: config.settings.env_value,
        default_rerank_url: config.settings.default_rerank_url,
    })
}

use super::{FamilyChoice as SharedChoice, FamilyRefusal};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_models::identity::provider_id::ProviderId;

// The SDK also matches super::FamilyChoice exhaustively and has no handler for these proxy configs.
pub enum FamilyChoice {
    Shared(SharedChoice),
    Dashscope(ProviderId),
    AzureAi,
    HuggingFace,
    FireworksAi,
}

#[must_use]
pub fn family_choice(config: SelectedConfig, provider: &str) -> FamilyChoice {
    if matches!(provider, "together_ai" | "bedrock") {
        return FamilyChoice::Shared(SharedChoice::Refused(FamilyRefusal::NotWired));
    }
    match config {
        SelectedConfig::Dashscope => FamilyChoice::Dashscope(ProviderId::Dashscope),
        SelectedConfig::Qwencloud => FamilyChoice::Dashscope(ProviderId::Qwencloud),
        SelectedConfig::QwenAiPlatform => FamilyChoice::Dashscope(ProviderId::QwenAiPlatform),
        SelectedConfig::AzureAi => FamilyChoice::AzureAi,
        SelectedConfig::HuggingFace => FamilyChoice::HuggingFace,
        SelectedConfig::FireworksAi => FamilyChoice::FireworksAi,
        SelectedConfig::Cohere
        | SelectedConfig::CohereV2
        | SelectedConfig::Infinity
        | SelectedConfig::JinaAi
        | SelectedConfig::Deepinfra
        | SelectedConfig::Voyage
        | SelectedConfig::HostedVllm
        | SelectedConfig::NvidiaRetrieval
        | SelectedConfig::NvidiaRanking
        | SelectedConfig::VertexAi
        | SelectedConfig::Watsonx => FamilyChoice::Shared(super::family_choice(config, provider)),
    }
}

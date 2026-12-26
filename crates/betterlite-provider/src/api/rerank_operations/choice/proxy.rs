use super::{FamilyChoice as SharedChoice, FamilyRefusal};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_core::embedding_rerank_providers::RerankConfig;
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
    let shared = match config {
        SelectedConfig::Cohere | SelectedConfig::CohereV2
            if !matches!(provider, "cohere" | "litellm_proxy") =>
        {
            SharedChoice::Refused(FamilyRefusal::Unsupported)
        }
        SelectedConfig::Cohere => SharedChoice::Family(RerankConfig::Cohere),
        SelectedConfig::CohereV2 => SharedChoice::Family(RerankConfig::CohereV2),
        SelectedConfig::Infinity => SharedChoice::Family(RerankConfig::Infinity),
        SelectedConfig::JinaAi => SharedChoice::Family(RerankConfig::JinaAi),
        SelectedConfig::Deepinfra => SharedChoice::Family(RerankConfig::Deepinfra),
        SelectedConfig::Voyage => SharedChoice::Family(RerankConfig::Voyage),
        SelectedConfig::HostedVllm => SharedChoice::HostedVllm,
        SelectedConfig::NvidiaRetrieval | SelectedConfig::NvidiaRanking => SharedChoice::Nvidia,
        SelectedConfig::VertexAi | SelectedConfig::Watsonx => {
            SharedChoice::Refused(FamilyRefusal::NotWired)
        }
        SelectedConfig::Dashscope => return FamilyChoice::Dashscope(ProviderId::Dashscope),
        SelectedConfig::Qwencloud => return FamilyChoice::Dashscope(ProviderId::Qwencloud),
        SelectedConfig::QwenAiPlatform => {
            return FamilyChoice::Dashscope(ProviderId::QwenAiPlatform);
        }
        SelectedConfig::AzureAi => return FamilyChoice::AzureAi,
        SelectedConfig::HuggingFace => return FamilyChoice::HuggingFace,
        SelectedConfig::FireworksAi => return FamilyChoice::FireworksAi,
    };
    FamilyChoice::Shared(shared)
}

use betterlite_core::routes::CallType;

use super::bedrock::BedrockPassthroughTranslation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughKind {
    Endpoint,
    LlmRoute,
}

// the two pass-through rows of LiteLLM's guardrail_translation_mappings, mirrored from B3574's kinds
pub const PASSTHROUGH_TABLE: [(CallType, PassthroughKind); 2] = [
    (CallType::PassThroughEndpoint, PassthroughKind::Endpoint),
    (CallType::AllmPassthroughRoute, PassthroughKind::LlmRoute),
];

#[must_use]
// ast-grep-ignore: no-one-line-functions
pub fn passthrough_provider_list<H>(
    bedrock: BedrockPassthroughTranslation<H>,
) -> Vec<(String, BedrockPassthroughTranslation<H>)> {
    vec![("bedrock".to_owned(), bedrock)]
}

mod tests;

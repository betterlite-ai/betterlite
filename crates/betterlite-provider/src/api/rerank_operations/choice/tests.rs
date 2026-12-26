#![cfg(test)]

use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use rstest::rstest;

use super::{FamilyChoice, FamilyRefusal, family_choice, proxy};

#[rstest]
#[case::together("together_ai")]
#[case::bedrock("bedrock")]
fn dedicated_handlers_remain_unwired(#[case] provider: &str) {
    let choice = proxy::family_choice(SelectedConfig::Cohere, provider);
    assert!(matches!(
        choice,
        proxy::FamilyChoice::Shared(FamilyChoice::Refused(FamilyRefusal::NotWired))
    ));
}

#[test]
fn sdk_and_proxy_choices() {
    assert!(matches!(
        family_choice(SelectedConfig::AzureAi, "azure_ai"),
        FamilyChoice::Refused(FamilyRefusal::NotWired)
    ));
    assert!(matches!(
        family_choice(SelectedConfig::Cohere, "cohere"),
        FamilyChoice::Family(_)
    ));
    assert!(matches!(
        family_choice(SelectedConfig::CohereV2, "litellm_proxy"),
        FamilyChoice::Family(_)
    ));
    assert!(matches!(
        family_choice(SelectedConfig::Cohere, "unknown"),
        FamilyChoice::Refused(FamilyRefusal::Unsupported)
    ));
}

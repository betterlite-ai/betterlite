use betterlite_config::sections::full_model_metadata::TogetherLimits;
use betterlite_models::provider_model_sets::ProviderModelSets;
use rstest::rstest;

use super::{lookup, selected_target, target};
use crate::cost::call_price::model_names::select_prefetch_target;
use crate::cost::completion::resolver::together_category;
use crate::routes::CallType;

#[test]
fn together_categories_use_the_first_matching_signed_limit() {
    let tiers = TogetherLimits {
        chat: [-1, 8, 21, 41, 80, 110],
        embedding: [150, 355],
    };
    assert_eq!(
        together_category(&tiers, "model-0B", CallType::Completion),
        "together-ai-4.1b-8b"
    );
    assert_eq!(
        together_category(&tiers, "mixtral-8x7B", CallType::Completion),
        "together-ai-4.1b-8b"
    );
    assert_eq!(
        together_category(&tiers, "embed-356M", CallType::Aembedding),
        "embed-356m"
    );
}
#[test]
fn together_rounds_the_first_size_above_exact_binary_precision() {
    let limits = TogetherLimits {
        chat: [0x0020_0000_0000_0000, 8, 21, 41, 80, 110],
        embedding: [150, 350],
    };
    let model = "togethercomputer/example-9007199254740993b-7b";
    let tier = |name| together_category(&limits, name, CallType::Completion);
    assert_eq!(tier(model), "together-ai-up-to-4b");
    let larger = "togethercomputer/example-9007199254740994b-7b";
    assert_eq!(tier(larger), larger);
}
#[test]
fn configured_tiers_change_the_prefetch_target() {
    let tiers = TogetherLimits {
        chat: [7, 8, 21, 41, 80, 110],
        embedding: [50, 350],
    };
    let chat = select_prefetch_target(
        &lookup(),
        &ProviderModelSets::default(),
        target("togethercomputer/example-7b", None),
        CallType::Completion,
        &tiers,
    )
    .expect("a togethercomputer model is selected");
    assert_eq!(chat.model, "together-ai-up-to-4b");
    let embedding = select_prefetch_target(
        &lookup(),
        &ProviderModelSets::default(),
        target("togethercomputer/embed-100m", None),
        CallType::Embedding,
        &tiers,
    )
    .expect("an embedding model is selected");
    assert_eq!(embedding.model, "together-ai-embedding-151m-to-350m");
    let platform = selected_target(
        target("togethercomputer/example-7b", None),
        CallType::Completion,
    )
    .expect("a togethercomputer model is selected");
    assert_eq!(platform.model, "together-ai-4.1b-8b");
}
#[rstest]
#[case::four("4b", "together-ai-up-to-4b")]
#[case::eight("8b", "together-ai-4.1b-8b")]
#[case::twenty_one("21b", "together-ai-8.1b-21b")]
#[case::forty_one("41b", "together-ai-21.1b-41b")]
#[case::eighty("80b", "together-ai-41.1b-80b")]
#[case::last("110b", "together-ai-81.1b-110b")]
#[case::above("111b", "111b")]
#[case::first_match("base-21b-4b", "together-ai-8.1b-21b")]
fn together_chat_thresholds_are_inclusive(#[case] model: &str, #[case] expected: &str) {
    let limits = TogetherLimits::default();
    assert_eq!(
        together_category(&limits, model, CallType::Completion),
        expected
    );
}

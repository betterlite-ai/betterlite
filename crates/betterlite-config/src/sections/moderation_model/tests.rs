#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("{}", None)]
#[case::configured(
    "general_settings: {moderation_model: omni-moderation-latest}",
    Some("omni-moderation-latest")
)]
#[case::null("general_settings: {moderation_model: null}", None)]
fn moderations_moderation_tests_behavior(#[case] source: &str, #[case] expected: Option<&str>) {
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .moderation_model;
    assert_eq!(settings.moderation_model.as_deref(), expected);
}

#[rstest]
#[case::absent("{}", None, None)]
#[case::completion("general_settings: {completion_model: gpt-4o}", Some("gpt-4o"), None)]
#[case::image(
    "general_settings: {image_generation_model: dall-e-3}",
    None,
    Some("dall-e-3")
)]
#[case::both(
    "general_settings: {completion_model: gpt-4o, image_generation_model: dall-e-3}",
    Some("gpt-4o"),
    Some("dall-e-3")
)]
#[case::nulls(
    "general_settings: {completion_model: null, image_generation_model: null}",
    None,
    None
)]
fn inference_defaults_load(
    #[case] source: &str,
    #[case] completion: Option<&str>,
    #[case] image: Option<&str>,
) {
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .moderation_model;
    assert_eq!(settings.completion_model.as_deref(), completion);
    assert_eq!(settings.image_generation_model.as_deref(), image);
}

#[test]
fn the_moderation_model_rejects_wrong_types() {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {moderation_model: [omni-moderation-latest]}")
    .unwrap_err();
    assert!(error.to_string().contains("moderation_model"));
}

#![cfg(test)]

use super::{Compatible, NATIVE_SLUGS};
use crate::provider::Adapter;
use betterlite_models::json_provider_registry::JSONProviderRegistry;

#[test]
fn compatible_from_slug_binds_native_and_json_descriptors() {
    for slug in [
        "openai_like",
        "deepseek",
        "cometapi",
        "text-completion-inception",
    ] {
        assert!(Compatible::from_slug(slug).is_some(), "{slug}");
    }
    for slug in NATIVE_SLUGS {
        assert!(Compatible::from_slug(slug).is_some(), "{slug}");
    }
    let registry = JSONProviderRegistry::load();
    for slug in registry.providers.keys() {
        assert!(Compatible::from_slug(&slug.to_string()).is_some(), "{slug}");
    }
    assert!(Compatible::from_slug("openai").is_none());
    assert!(Compatible::from_slug("not-a-provider").is_none());
}

#![cfg(test)]
use super::*;
use betterlite_openai::mistral_embedding::MistralEmbeddingConfig;
use secrecy::ExposeSecret as _;

#[test]
fn fim_consumes_only_aliases_it_checks() {
    let settings = Settings {
        global_base: Some("global".to_owned()),
        fim_key: Some(SecretString::from("global-key")),
        ..Settings::default()
    };
    let mut options: Object =
        serde_json::from_str(r#"{"api_base":"first","base_url":"second"}"#).unwrap();
    let explicit = SecretString::from("explicit-key");
    let (base, key) = fim_target(Some("explicit"), Some(&explicit), &mut options, &settings);
    assert_eq!(base, "explicit");
    assert_eq!(key.unwrap().expose_secret(), "explicit-key");
    assert_eq!(options.len(), 2);
    for (expected, count) in [("first", 1_usize), ("second", 0), ("global", 0)] {
        let (url, token) = fim_target(None, None, &mut options, &settings);
        assert_eq!(url, expected);
        assert_eq!(token.unwrap().expose_secret(), "global-key");
        assert_eq!(options.len(), count);
    }
    let (url, key_default) = fim_target(None, None, &mut options, &Settings::default());
    assert_eq!(url, "https://codestral.mistral.ai/v1/fim/completions");
    assert!(key_default.is_none());
}

#[test]
fn effort_uses_the_mistral_entry() {
    let catalog = ModelCostMap::parse(br#"{"mistral/m":{"reasoning_effort_levels":["high"]},"m":{"reasoning_effort_levels":["low"]}}"#).unwrap();
    let selector = Efforts(Some(&catalog));
    assert_eq!(
        selector.accepted_effort("m", "medium").as_deref(),
        Some("high")
    );
    assert_eq!(selector.accepted_effort("unknown", "medium"), None);
    assert_eq!(selector.accepted_effort("m", "unknown"), None);
}

#[test]
fn encoding_only_including_null() {
    let mut target = Object::new();
    let request: Object =
        serde_json::from_str(r#"{"user":"a","encoding_format":"float","dimensions":2}"#).unwrap();
    assert_eq!(
        serde_json::to_string(&MistralEmbeddingConfig::default()).unwrap(),
        "{}"
    );
    MistralEmbeddingConfig::map_openai_params(&request, &mut target);
    assert_eq!(
        serde_json::to_string(&target).unwrap(),
        r#"{"encoding_format":"float"}"#
    );
    let null = serde_json::from_str(r#"{"encoding_format":null}"#).unwrap();
    MistralEmbeddingConfig::map_openai_params(&null, &mut target);
    MistralEmbeddingConfig::map_openai_params(&Object::new(), &mut target);
    assert_eq!(
        serde_json::to_string(&target).unwrap(),
        r#"{"encoding_format":null}"#
    );
}

use crate::dispatch::tests::support::{RecordingLog, Trace, context, deployment};
use crate::dispatch::{Dispatch, NoRules};
use betterlite_openai::chat::deployment::Provider;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

#[test]
fn shared_adapter_keeps_the_qualified_model() {
    for slug in ["mistral", "codestral", "xai", "text-completion-codestral"] {
        let mut target = deployment("id", Duration::from_secs(8));
        target.litellm_model = format!("{slug}/org/m");
        target.provider = Provider::Unsupported {
            model: target.litellm_model.clone(),
        };
        let dispatch = Dispatch::new(
            vec![target],
            Arc::new(NoRules),
            Arc::new(RecordingLog::new(Trace::default())),
        );
        let call = dispatch
            .bounded_deployment("id", "call", &context(None, UNIX_EPOCH))
            .unwrap();
        let Provider::Unsupported { model } = call.provider else {
            panic!("expected a custom deployment")
        };
        let prefix = slug.strip_prefix("text-completion-").unwrap_or(slug);
        assert_eq!(model, format!("{prefix}/{slug}/org/m"));
        assert_eq!(call.litellm_model, format!("{slug}/org/m"));
    }
}

#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::types::Config;
use secrecy::ExposeSecret;

// LiteLLM's generic_guardrail_api/example_config.yaml as shipped, behind a document marker so the file does not open with a comment
const VERBATIM: &str = include_str!("fixtures/generic_guardrail_example/verbatim.yaml");
const TOP_LEVEL: &str = include_str!("fixtures/generic_guardrail_example/top_level.yaml");

fn load(source: &str) -> Result<Config, ConfigError> {
    let lookup = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "sk-openai".to_owned()),
        (
            "GENERIC_GUARDRAIL_API_KEY".to_owned(),
            "generic-key".to_owned(),
        ),
    ]);
    ConfigLoader { lookup }.load(source)
}

// initialize_guardrails reads litellm_settings.guardrails as {name: spec} maps, so GuardrailItem(**"my-generic-guardrail") raises at startup
#[test]
fn the_shipped_example_fails_to_load_on_its_legacy_list_entry() {
    let Err(ConfigError::Yaml { source }) = load(VERBATIM) else {
        panic!("a v2 entry under litellm_settings.guardrails loads");
    };
    let message = source.to_string();
    assert!(message.contains("my-generic-guardrail"), "{message}");
}

#[test]
fn the_entry_under_top_level_guardrails_loads_every_value() {
    let config = load(TOP_LEVEL).unwrap();
    let [guardrail] = config.sections.guardrail_params.guardrails.as_slice() else {
        panic!("the top-level entry loads as one guardrail");
    };
    assert_eq!(guardrail.guardrail_name, "my-generic-guardrail");
    let params = &guardrail.litellm_params;
    assert_eq!(params.guardrail, "generic_guardrail_api");
    assert_eq!(params.mode, LitellmParamsMode::One("pre_call".to_owned()));
    let fields = &params.base.fields;
    assert_eq!(fields.api_base.as_deref(), Some("http://localhost:8080"));
    assert_eq!(fields.unreachable_fallback, UnreachableFallback::FailClosed);
    assert_eq!(fields.default_on, Some(false));
    assert_eq!(
        fields.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("generic-key")
    );
    let specific = fields
        .provider_specific_params
        .as_ref()
        .map(|specific| &specific.0);
    let expected = BTreeMap::from([
        (
            "api_version".to_owned(),
            GuardrailValue::Text("v1".to_owned()),
        ),
        (
            "custom_param".to_owned(),
            GuardrailValue::Text("value".to_owned()),
        ),
    ]);
    assert_eq!(specific, Some(&expected));
}

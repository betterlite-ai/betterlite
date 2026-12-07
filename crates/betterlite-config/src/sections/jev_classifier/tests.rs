#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;
use secrecy::ExposeSecret as _;

use crate::loader::ConfigLoader;
use crate::sections::jev_classifier::{
    Config, DEFAULT_BREAKER_ENABLED, DEFAULT_COOLDOWN_SECONDS, DEFAULT_MODEL, DEFAULT_TIMEOUT_MS,
    Settings,
};

const KEY: &str = "sk-typesafe";

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.jev_classifier)
        .map_err(|error| error.to_string())
}

// the router entry the JEV section reads, with the jev body indented under complexity_router_config
fn router(fields: &str) -> String {
    format!(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n{fields}"
    )
}

fn jev_fields(extra: &str) -> String {
    format!("        classifier_type: jev\n        jev_classifier_config:\n{extra}")
}

fn configured(fields: &str, variables: &[(&str, &str)]) -> Result<Config, String> {
    let resolved = settings(&router(fields), variables)?;
    resolved.deployments[0]
        .clone()
        .ok_or_else(|| "the router has no JEV config".to_owned())
}

fn defaults() -> Config {
    Config {
        deployment_name: None,
        model: DEFAULT_MODEL.to_owned(),
        api_key: None,
        api_base: None,
        timeout_ms: DEFAULT_TIMEOUT_MS,
        instructions: None,
        circuit_breaker_enabled: DEFAULT_BREAKER_ENABLED,
        circuit_breaker_cooldown_seconds: DEFAULT_COOLDOWN_SECONDS,
    }
}

#[test]
fn an_empty_jev_config_resolves_to_the_pinned_defaults() {
    let found = configured(&jev_fields("          {}\n"), &[]).unwrap();
    assert_eq!(found.model, "jev-latest");
    assert_eq!(found.timeout_ms, 3000);
    assert!(found.circuit_breaker_enabled);
    assert!((found.circuit_breaker_cooldown_seconds - 30.0_f64).abs() < f64::EPSILON);
    assert_eq!(found.deployment_name, None);
    assert_eq!(found.api_key, None);
    assert_eq!(found.api_base, None);
    assert_eq!(found.instructions, None);
    assert_eq!(DEFAULT_MODEL, "jev-latest");
    assert_eq!(DEFAULT_TIMEOUT_MS, 3000);
    const { assert!(DEFAULT_BREAKER_ENABLED) };
    assert!((DEFAULT_COOLDOWN_SECONDS - 30.0_f64).abs() < f64::EPSILON);
    assert_eq!(defaults().model, found.model);
}

#[test]
fn a_deployment_without_the_router_config_keeps_its_index() {
    let source = concat!(
        "model_list:\n",
        "  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n",
        "  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n",
        "      complexity_router_config:\n",
        "        classifier_type: jev\n",
        "        jev_classifier_config:\n          api_key: sk-typesafe\n"
    );
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(resolved.deployments.len(), 2);
    assert!(resolved.deployments[0].is_none());
    assert_eq!(
        resolved.deployments[1]
            .as_ref()
            .map(|config| config.model.as_str()),
        Some("jev-latest")
    );
}

#[test]
fn a_router_that_does_not_use_jev_has_no_config() {
    let found = settings(&router("        classifier_type: heuristic\n"), &[]).unwrap();
    assert!(found.deployments[0].is_none());
}

#[test]
fn the_classifier_type_and_the_jev_config_require_each_other() {
    let missing = settings(&router("        classifier_type: jev\n"), &[]).unwrap_err();
    assert!(missing.contains("jev_classifier_config"), "{missing}");
    let stray = settings(
        &router(
            "        classifier_type: heuristic\n        jev_classifier_config:\n          api_key: sk\n",
        ),
        &[],
    )
    .unwrap_err();
    assert!(stray.contains("jev_classifier_config"), "{stray}");
    let unknown = settings(&router("        classifier_type: jevish\n"), &[]).unwrap_err();
    assert!(unknown.contains("classifier_type"), "{unknown}");
}

#[test]
fn declared_values_replace_the_defaults() {
    let extra = concat!(
        "          model: jev-large\n",
        "          api_key: os.environ/JEV_KEY\n",
        "          api_base: https://typesafe.internal\n",
        "          timeout_ms: 850\n",
        "          instructions: Pick the cheapest fitting tier.\n",
        "          circuit_breaker_enabled: false\n",
        "          circuit_breaker_cooldown_seconds: 12.5\n"
    );
    let found = configured(&jev_fields(extra), &[("JEV_KEY", KEY)]).unwrap();
    assert_eq!(found.model, "jev-large");
    assert_eq!(
        found.api_key.as_ref().map(|key| key.expose_secret()),
        Some(KEY)
    );
    assert_eq!(found.api_base.as_deref(), Some("https://typesafe.internal"));
    assert_eq!(found.timeout_ms, 850);
    assert_eq!(
        found.instructions.as_deref(),
        Some("Pick the cheapest fitting tier.")
    );
    assert!(!found.circuit_breaker_enabled);
    assert!((found.circuit_breaker_cooldown_seconds - 12.5_f64).abs() < f64::EPSILON);
}

#[test]
fn a_deployment_name_selects_the_router_deployment() {
    let found = configured(
        &jev_fields("          deployment_name: typesafe-deployment\n"),
        &[],
    )
    .unwrap();
    assert_eq!(
        found.deployment_name.as_deref(),
        Some("typesafe-deployment")
    );
    assert_eq!(found.api_key, None);
    assert_eq!(found.api_base, None);
}

#[test]
fn a_deployment_name_refuses_the_direct_connection() {
    for extra in [
        "          deployment_name: routed\n          api_key: sk\n",
        "          deployment_name: routed\n          api_base: https://typesafe.internal\n",
    ] {
        let error = configured(&jev_fields(extra), &[]).unwrap_err();
        assert!(error.contains("deployment_name"), "{error}");
    }
}

#[test]
fn an_explicit_base_requires_an_explicit_key() {
    let error = configured(
        &jev_fields("          api_base: https://typesafe.internal\n"),
        &[("TYPESAFE_API_KEY", KEY)],
    )
    .unwrap_err();
    assert!(error.contains("api_base"), "{error}");
    let found = configured(
        &jev_fields(
            "          api_key: sk-explicit\n          api_base: https://typesafe.internal\n",
        ),
        &[],
    )
    .unwrap();
    assert_eq!(found.api_base.as_deref(), Some("https://typesafe.internal"));
}

#[test]
fn the_environment_key_stands_in_for_the_config_key() {
    let found = configured(
        &jev_fields("          api_base: https://typesafe.internal\n"),
        &[("TYPESAFE_API_KEY", KEY)],
    )
    .unwrap();
    assert_eq!(
        found.api_key.as_ref().map(|key| key.expose_secret()),
        Some(KEY)
    );
}

#[test]
fn the_typesafe_environment_values_are_read_once() {
    let resolved = settings(
        &router("        classifier_type: jev\n        jev_classifier_config:\n          {}\n"),
        &[
            ("TYPESAFE_API_KEY", KEY),
            ("TYPESAFE_API_BASE", "https://env.typesafe"),
        ],
    )
    .unwrap();
    assert_eq!(
        resolved
            .typesafe_api_key
            .as_ref()
            .map(|key| key.expose_secret()),
        Some(KEY)
    );
    assert_eq!(
        resolved.typesafe_api_base.as_deref(),
        Some("https://env.typesafe")
    );
}

#[test]
fn empty_environment_values_count_as_unset() {
    let resolved = settings(
        &router("        classifier_type: jev\n        jev_classifier_config:\n          {}\n"),
        &[("TYPESAFE_API_KEY", ""), ("TYPESAFE_API_BASE", "")],
    )
    .unwrap();
    assert!(resolved.typesafe_api_key.is_none());
    assert!(resolved.typesafe_api_base.is_none());
    let extra = concat!(
        "          model: os.environ/JEV_MODEL\n",
        "          api_key: os.environ/JEV_KEY\n",
        "          api_base: os.environ/JEV_BASE\n",
        "          timeout_ms: os.environ/JEV_TIMEOUT\n",
        "          instructions: os.environ/JEV_INSTRUCTIONS\n",
        "          circuit_breaker_enabled: os.environ/JEV_BREAKER\n",
        "          circuit_breaker_cooldown_seconds: os.environ/JEV_COOLDOWN\n"
    );
    let found = configured(
        &jev_fields(extra),
        &[
            ("JEV_MODEL", ""),
            ("JEV_KEY", ""),
            ("JEV_BASE", ""),
            ("JEV_TIMEOUT", ""),
            ("JEV_INSTRUCTIONS", ""),
            ("JEV_BREAKER", ""),
            ("JEV_COOLDOWN", ""),
        ],
    )
    .unwrap();
    assert_eq!(found.model, DEFAULT_MODEL);
    assert_eq!(found.api_key, None);
    assert_eq!(found.api_base, None);
    assert_eq!(found.timeout_ms, DEFAULT_TIMEOUT_MS);
    assert_eq!(found.instructions, None);
    assert_eq!(found.circuit_breaker_enabled, DEFAULT_BREAKER_ENABLED);
    assert!(
        (found.circuit_breaker_cooldown_seconds - DEFAULT_COOLDOWN_SECONDS).abs() < f64::EPSILON
    );
}

#[test]
fn an_environment_reference_without_a_value_is_an_error() {
    let error = configured(
        &jev_fields("          api_key: os.environ/ABSENT_JEV_KEY\n"),
        &[],
    )
    .unwrap_err();
    assert!(error.contains("ABSENT_JEV_KEY"), "{error}");
    let timeout = configured(
        &jev_fields("          timeout_ms: os.environ/ABSENT_JEV_TIMEOUT\n"),
        &[],
    )
    .unwrap_err();
    assert!(timeout.contains("ABSENT_JEV_TIMEOUT"), "{timeout}");
}

#[rstest]
#[case("          timeout_ms: 0\n")]
#[case("          timeout_ms: -1\n")]
#[case("          timeout_ms: 1.5\n")]
#[case("          timeout_ms: \"400\"\n")]
fn a_timeout_the_declaration_refuses_is_rejected(#[case] extra: &str) {
    let error = configured(&jev_fields(extra), &[]).unwrap_err();
    assert!(error.contains("timeout_ms"), "{error}");
}

#[test]
fn the_smallest_declared_timeout_is_accepted() {
    let found = configured(&jev_fields("          timeout_ms: 1\n"), &[]).unwrap();
    assert_eq!(found.timeout_ms, 1);
}

#[rstest]
#[case("          circuit_breaker_cooldown_seconds: 0\n")]
#[case("          circuit_breaker_cooldown_seconds: -1.5\n")]
fn a_cooldown_the_declaration_refuses_is_rejected(#[case] extra: &str) {
    let error = configured(&jev_fields(extra), &[]).unwrap_err();
    assert!(
        error.contains("circuit_breaker_cooldown_seconds"),
        "{error}"
    );
}

#[test]
fn a_non_finite_cooldown_is_rejected() {
    let error = configured(
        &jev_fields("          circuit_breaker_cooldown_seconds: os.environ/JEV_COOLDOWN\n"),
        &[("JEV_COOLDOWN", "-inf")],
    )
    .unwrap_err();
    assert!(
        error.contains("circuit_breaker_cooldown_seconds"),
        "{error}"
    );
}

#[test]
fn a_quoted_boolean_beside_an_environment_reference_is_rejected() {
    let error = configured(
        &jev_fields("          circuit_breaker_enabled: \"true\"\n"),
        &[],
    )
    .unwrap_err();
    assert!(error.contains("circuit_breaker_enabled"), "{error}");
}

#[test]
fn the_breaker_flag_reads_its_environment_reference() {
    let found = configured(
        &jev_fields("          circuit_breaker_enabled: os.environ/JEV_BREAKER\n"),
        &[("JEV_BREAKER", "false")],
    )
    .unwrap();
    assert!(!found.circuit_breaker_enabled);
}

#[rstest]
#[case("          deployment_name: \"   \"\n", "deployment_name")]
#[case("          api_key: \"   \"\n", "api_key")]
#[case("          instructions: \"   \"\n", "instructions")]
fn a_blank_string_is_rejected(#[case] extra: &str, #[case] path: &str) {
    let error = configured(&jev_fields(extra), &[]).unwrap_err();
    assert!(error.contains(path), "{error}");
}

#[test]
fn every_string_key_resolves_an_environment_reference() {
    let extra = concat!("          deployment_name: os.environ/JEV_DEPLOYMENT\n");
    let found = configured(&jev_fields(extra), &[("JEV_DEPLOYMENT", "routed")]).unwrap();
    assert_eq!(found.deployment_name.as_deref(), Some("routed"));
    let found = configured(
        &jev_fields(
            "          api_key: os.environ/JEV_KEY\n          api_base: os.environ/JEV_BASE\n",
        ),
        &[("JEV_KEY", KEY), ("JEV_BASE", "https://env.typesafe")],
    )
    .unwrap();
    assert_eq!(found.api_base.as_deref(), Some("https://env.typesafe"));
    let found = configured(
        &jev_fields("          model: os.environ/JEV_MODEL\n"),
        &[("JEV_MODEL", "jev-large")],
    )
    .unwrap();
    assert_eq!(found.model, "jev-large");
    let found = configured(
        &jev_fields("          instructions: os.environ/JEV_INSTRUCTIONS\n"),
        &[("JEV_INSTRUCTIONS", "Tier it.")],
    )
    .unwrap();
    assert_eq!(found.instructions.as_deref(), Some("Tier it."));
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/jev-classifier-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("every corpus seed has a name");
    let lookup = BTreeMap::from([("JEV_CORPUS_KEY".to_owned(), KEY.to_owned())]);
    let outcome = ConfigLoader { lookup }.load(&source);
    if name.contains("invalid") {
        let _error = outcome.unwrap_err();
        return;
    }
    let resolved = outcome.expect("every valid corpus seed loads");
    let config = resolved.sections.jev_classifier.deployments[0]
        .as_ref()
        .expect("the valid seed keeps its jev_classifier_config");
    assert_eq!(config.model, DEFAULT_MODEL);
    assert_eq!(
        config.api_key.as_ref().map(|key| key.expose_secret()),
        Some(KEY)
    );
}

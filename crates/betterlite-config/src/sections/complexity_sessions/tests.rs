#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::ConfigLoader;
use crate::sections::complexity_sessions::{
    ClassificationMode, Config, DEFAULT_DEPLOYMENT_AFFINITY, DEFAULT_SESSION_AFFINITY,
    DEFAULT_SESSION_AFFINITY_TTL, PluginsFlag, Settings,
};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.complexity_sessions)
        .map_err(|error| error.to_string())
}

fn router(fields: &str) -> String {
    format!(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n{fields}"
    )
}

fn config(fields: &str) -> Config {
    settings(&router(fields), &[]).unwrap().deployments[0].unwrap()
}

#[test]
fn the_defaults_are_the_pinned_litellm_values() {
    let defaults = Config::default();
    assert_eq!(
        defaults.classification_mode,
        ClassificationMode::EveryRequest
    );
    assert_eq!(defaults.session_affinity, DEFAULT_SESSION_AFFINITY);
    assert_eq!(defaults.deployment_affinity, DEFAULT_DEPLOYMENT_AFFINITY);
    assert_eq!(
        defaults.session_affinity_ttl_seconds,
        DEFAULT_SESSION_AFFINITY_TTL
    );
    assert!(!defaults.plugins_configured.0);
    assert!(!defaults.uses_tier_pin());
    assert!(defaults.uses_deployment_pin());
}

#[test]
fn a_deployment_without_the_key_keeps_its_index() {
    let source =
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n";
    let found = settings(source, &[]).unwrap();
    assert_eq!(found.deployments, vec![None]);
    assert!(found.deployments.first().and_then(Option::as_ref).is_none());
}

#[test]
fn declared_values_replace_the_defaults() {
    let declared = config(
        "        classification_mode: user_turn\n        session_affinity: true\n        deployment_affinity: false\n        session_affinity_ttl_seconds: 90\n",
    );
    assert_eq!(
        declared,
        Config {
            classification_mode: ClassificationMode::UserTurn,
            session_affinity: true,
            deployment_affinity: false,
            session_affinity_ttl_seconds: 90,
            plugins_configured: PluginsFlag(false),
        }
    );
}

#[test]
fn a_classification_mode_from_the_environment_resolves() {
    let found = settings(
        &router("        classification_mode: os.environ/MODE\n"),
        &[("MODE", "user_turn")],
    )
    .unwrap();
    assert_eq!(
        found.deployments[0].unwrap().classification_mode,
        ClassificationMode::UserTurn
    );
}

#[test]
fn an_empty_classification_mode_variable_takes_the_default() {
    let found = settings(
        &router("        classification_mode: os.environ/MODE\n"),
        &[("MODE", "")],
    )
    .unwrap();
    assert_eq!(
        found.deployments[0].unwrap().classification_mode,
        ClassificationMode::EveryRequest
    );
}

#[test]
fn an_unknown_classification_mode_is_an_error() {
    let error = settings(&router("        classification_mode: sometimes\n"), &[]).unwrap_err();
    assert!(error.contains("classification_mode"), "{error}");
}

#[test]
fn a_missing_classification_mode_variable_is_an_error() {
    let error = settings(
        &router("        classification_mode: os.environ/MODE\n"),
        &[],
    )
    .unwrap_err();
    assert!(error.contains("MODE"), "{error}");
}

#[test]
fn flags_read_literals_and_environment_values() {
    let declared = config("        session_affinity: true\n        deployment_affinity: false\n");
    assert!(declared.session_affinity);
    assert!(!declared.deployment_affinity);
    let on = settings(
        &router("        session_affinity: os.environ/SESSION\n"),
        &[("SESSION", "yes")],
    )
    .unwrap();
    assert!(on.deployments[0].unwrap().session_affinity);
    let off = settings(
        &router("        session_affinity: os.environ/SESSION\n"),
        &[("SESSION", "off")],
    )
    .unwrap();
    assert!(!off.deployments[0].unwrap().session_affinity);
}

#[test]
fn an_empty_environment_flag_takes_the_default() {
    let found = settings(
        &router("        deployment_affinity: os.environ/AFFINITY\n"),
        &[("AFFINITY", "")],
    )
    .unwrap();
    assert!(found.deployments[0].unwrap().deployment_affinity);
}

#[test]
fn a_wrong_word_flag_is_an_error() {
    let error = settings(&router("        session_affinity: maybe\n"), &[]).unwrap_err();
    assert!(error.contains("session_affinity"), "{error}");
}

#[test]
fn the_ttl_defaults_when_absent_and_rejects_zero() {
    assert_eq!(
        config("        classification_mode: every_request\n").session_affinity_ttl_seconds,
        3600
    );
    let error = settings(&router("        session_affinity_ttl_seconds: 0\n"), &[]).unwrap_err();
    assert!(error.contains("session_affinity_ttl_seconds"), "{error}");
    assert_eq!(
        config("        session_affinity_ttl_seconds: 1\n").session_affinity_ttl_seconds,
        1
    );
}

#[test]
fn the_ttl_reads_an_environment_value() {
    let set = settings(
        &router("        session_affinity_ttl_seconds: os.environ/TTL\n"),
        &[("TTL", "120")],
    )
    .unwrap();
    assert_eq!(
        set.deployments[0].unwrap().session_affinity_ttl_seconds,
        120
    );
    let empty = settings(
        &router("        session_affinity_ttl_seconds: os.environ/TTL\n"),
        &[("TTL", "")],
    )
    .unwrap();
    assert_eq!(
        empty.deployments[0].unwrap().session_affinity_ttl_seconds,
        3600
    );
}

#[test]
fn the_ttl_rejects_a_non_number() {
    let error = settings(&router("        session_affinity_ttl_seconds: soon\n"), &[]).unwrap_err();
    assert!(error.contains("session_affinity_ttl_seconds"), "{error}");
}

// _uses_tier_pin: user_turn or session_affinity turns the pin machinery on, plugins turn it off
#[test]
fn the_pin_switches_follow_the_affinity_flags() {
    let every_request = Config::default();
    assert!(!every_request.uses_tier_pin());
    assert!(every_request.uses_deployment_pin());
    let user_turn = Config {
        classification_mode: ClassificationMode::UserTurn,
        session_affinity: DEFAULT_SESSION_AFFINITY,
        deployment_affinity: false,
        session_affinity_ttl_seconds: DEFAULT_SESSION_AFFINITY_TTL,
        plugins_configured: PluginsFlag(false),
    };
    assert!(user_turn.uses_tier_pin());
    assert!(user_turn.uses_deployment_pin());
    let session = Config {
        classification_mode: ClassificationMode::EveryRequest,
        session_affinity: true,
        deployment_affinity: false,
        session_affinity_ttl_seconds: DEFAULT_SESSION_AFFINITY_TTL,
        plugins_configured: PluginsFlag(false),
    };
    assert!(session.uses_tier_pin());
    assert!(session.uses_deployment_pin());
    let plugins = Config {
        classification_mode: ClassificationMode::EveryRequest,
        session_affinity: true,
        deployment_affinity: DEFAULT_DEPLOYMENT_AFFINITY,
        session_affinity_ttl_seconds: DEFAULT_SESSION_AFFINITY_TTL,
        plugins_configured: PluginsFlag(true),
    };
    assert!(!plugins.uses_tier_pin());
    assert!(!plugins.uses_deployment_pin());
}

#[test]
fn an_empty_plugin_list_keeps_the_pin_machinery() {
    let empty = config("        plugins: []\n");
    assert!(!empty.plugins_configured.0);
    assert!(empty.uses_deployment_pin());
    let plugins = config("        plugins: [policy.plugins.budget]\n");
    assert!(plugins.plugins_configured.0);
    assert!(!plugins.uses_deployment_pin());
}

#[test]
fn a_router_configuring_no_pin_turns_the_deployment_pin_off() {
    let declared = config("        deployment_affinity: false\n");
    assert!(!declared.uses_deployment_pin());
}

#[test]
fn deployments_stay_index_aligned_with_the_model_list() {
    let source = "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n        session_affinity: true\n";
    let found = settings(source, &[]).unwrap();
    assert_eq!(found.deployments.len(), 2);
    assert!(found.deployments[0].is_none());
    assert!(found.deployments[1].unwrap().session_affinity);
    assert!(found.deployments.get(1).and_then(Option::as_ref).is_some());
    assert!(found.deployments.get(2).and_then(Option::as_ref).is_none());
}

#[test]
fn an_extra_router_config_key_is_allowed() {
    // ComplexityRouterConfig is extra="allow", and the other section views claim these siblings
    let declared = config("        tiers:\n          SIMPLE: mini\n        mystery: true\n");
    assert_eq!(declared, Config::default());
}

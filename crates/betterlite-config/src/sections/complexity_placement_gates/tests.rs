#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sections::complexity_placement_gates::{Config, Settings};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.complexity_placement_gates)
        .map_err(|error| error.to_string())
}

fn router(fields: &str) -> String {
    format!(
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n{fields}"
    )
}

#[test]
fn a_deployment_without_the_key_keeps_its_index() {
    let source =
        "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n";
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(
        resolved,
        Settings {
            deployments: vec![None],
        }
    );
}

#[test]
fn the_defaults_are_the_pinned_litellm_values() {
    assert_eq!(
        Config::default(),
        Config {
            modality_routing: false,
            modality_pin_override: false,
        }
    );
}

#[test]
fn an_empty_router_config_resolves_to_the_defaults() {
    let source = "model_list:\n  - model_name: router\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config: {}\n";
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(resolved.deployments, vec![Some(Config::default())]);
}

#[test]
fn declared_values_replace_the_defaults() {
    let source = router("        modality_routing: true\n        modality_pin_override: true\n");
    let resolved = settings(&source, &[]).unwrap();
    assert_eq!(
        resolved.deployments,
        vec![Some(Config {
            modality_routing: true,
            modality_pin_override: true,
        })]
    );
}

#[test]
fn an_each_flag_keeps_its_own_default() {
    let source = router("        modality_pin_override: true\n");
    let resolved = settings(&source, &[]).unwrap();
    assert_eq!(
        resolved.deployments,
        vec![Some(Config {
            modality_routing: false,
            modality_pin_override: true,
        })]
    );
}

#[test]
fn an_environment_flag_resolves_to_a_bool() {
    let source = router("        modality_routing: os.environ/MODALITY\n");
    let resolved = settings(&source, &[("MODALITY", "yes")]).unwrap();
    assert!(resolved.deployments[0].unwrap().modality_routing);
}

#[test]
fn an_environment_flag_of_explicit_false_stays_off() {
    let source = router("        modality_routing: os.environ/MODALITY\n");
    let resolved = settings(&source, &[("MODALITY", "off")]).unwrap();
    assert!(!resolved.deployments[0].unwrap().modality_routing);
}

#[test]
fn an_empty_environment_flag_takes_the_default() {
    let source = router("        modality_routing: os.environ/MODALITY\n");
    let resolved = settings(&source, &[("MODALITY", "")]).unwrap();
    assert_eq!(resolved.deployments, vec![Some(Config::default())]);
}

#[test]
fn a_missing_environment_flag_is_an_error() {
    let source = router("        modality_routing: os.environ/MODALITY\n");
    let error = settings(&source, &[]).unwrap_err();
    assert!(error.contains("MODALITY"), "{error}");
}

#[test]
fn a_text_flag_of_an_unknown_word_is_an_error() {
    let source = router("        modality_routing: maybe\n");
    let error = settings(&source, &[]).unwrap_err();
    assert!(error.contains("modality_routing"), "{error}");
}

#[test]
fn a_numeric_flag_is_rejected() {
    let source = router("        modality_routing: 1\n");
    let error = settings(&source, &[]).unwrap_err();
    assert!(error.contains("RawFlag"), "{error}");
}

#[test]
fn the_router_sibling_keys_do_not_become_unsupported() {
    let source = router(
        "        modality_routing: true\n        tiers:\n          simple: mini\n        default_model: openai/gpt-4o\n",
    );
    let resolved = settings(&source, &[]).unwrap();
    assert!(resolved.deployments[0].unwrap().modality_routing);
}

#[test]
fn each_deployment_resolves_its_own_flags() {
    let source = "model_list:\n  - model_name: gates\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n        modality_routing: true\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o-mini\n";
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(
        resolved.deployments,
        vec![
            Some(Config {
                modality_routing: true,
                modality_pin_override: false,
            }),
            None,
        ]
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/complexity-placement-gates-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let invalid = path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.contains("-invalid"));
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let loaded = ConfigLoader { lookup }.load(&source);
    if invalid {
        assert!(loaded.is_err(), "the invalid seed must fail the parser");
        return;
    }
    let config = loaded.expect("the valid seed loads");
    assert_eq!(
        config.sections.complexity_placement_gates.deployments,
        vec![
            Some(Config {
                modality_routing: true,
                modality_pin_override: true,
            }),
            None,
        ]
    );
}

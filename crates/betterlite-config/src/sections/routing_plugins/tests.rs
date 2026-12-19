#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sections::routing_plugins::{ComplexityPlugins, Settings};

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.routing_plugins)
        .map_err(|error| error.to_string())
}

fn complexity(fields: &str) -> String {
    format!(
        "model_list:\n  - model_name: auto\n    litellm_params:\n      model: auto\n      complexity_router_config:\n        classifier_type: custom\n{fields}"
    )
}

fn plugins(millis: u64, plugin: Option<&str>) -> ComplexityPlugins {
    ComplexityPlugins {
        plugins: Vec::new(),
        classifier_plugin: plugin.map(str::to_owned),
        classifier_timeout: Duration::from_millis(millis),
    }
}

#[test]
fn router_plugins_keep_config_order() {
    let source = "router_settings:\n  plugins: [pkg.second.plugin, pkg.first.plugin]\n";
    let settings = load(source, &[]).unwrap();
    assert_eq!(
        settings.router_plugins,
        vec!["pkg.second.plugin", "pkg.first.plugin"]
    );
    assert!(settings.deployments.is_empty());
}

#[rstest]
#[case::default_budget("        classifier_plugin: pkg.cls\n", &[], plugins(3000, Some("pkg.cls")))]
#[case::classifier_path("        classifier_plugin: os.environ/CLS\n", &[("CLS", "policy.classifier")], plugins(3000, Some("policy.classifier")))]
#[case::one_millisecond("        classifier_plugin_timeout_ms: 1\n", &[], plugins(1, None))]
#[case::environment("        classifier_plugin_timeout_ms: os.environ/BUDGET\n", &[("BUDGET", "250")], plugins(250, None))]
#[case::empty_environment("        classifier_plugin_timeout_ms: os.environ/BUDGET\n", &[("BUDGET", "")], plugins(3000, None))]
fn classifier_budget_resolves(
    #[case] fields: &str,
    #[case] variables: &[(&str, &str)],
    #[case] expected: ComplexityPlugins,
) {
    let settings = load(&complexity(fields), variables).unwrap();
    assert_eq!(settings.deployments, vec![Some(expected)]);
}

#[test]
fn missing_classifier_env_names_the_field() {
    let source = complexity("        classifier_plugin: os.environ/CLS\n");
    let error = load(&source, &[]).unwrap_err();
    assert_eq!(
        error,
        "environment variable CLS for model_list.0.litellm_params.complexity_router_config.classifier_plugin is not set"
    );
}

#[rstest]
#[case::zero("        classifier_plugin_timeout_ms: 0\n")]
#[case::negative("        classifier_plugin_timeout_ms: -5\n")]
#[case::fraction("        classifier_plugin_timeout_ms: 2.5\n")]
#[case::boolean("        classifier_plugin_timeout_ms: true\n")]
fn classifier_budget_rejects(#[case] fields: &str) {
    let error = load(&complexity(fields), &[]).unwrap_err();
    assert!(error.contains("classifier_plugin_timeout_ms"), "{error}");
}

#[test]
fn deployments_without_router_config_stay_unset() {
    let source =
        "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n";
    assert_eq!(load(source, &[]).unwrap().deployments, vec![None]);
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/routing-plugins-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let loaded = load(&source, &[]);
    if name.contains("-valid") {
        let settings = loaded.unwrap();
        assert_eq!(settings.router_plugins, vec!["policy.plugins.budget"]);
    } else {
        loaded.unwrap_err();
    }
}

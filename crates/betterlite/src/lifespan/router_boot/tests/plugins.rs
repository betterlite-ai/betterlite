use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::routing_plugins::{
    ClassifierPlugin as _, RoutingContext, RoutingPlugin as _, Verdict, parse_plugin_context,
};
use betterlite_server_inference::routing_plugins::PluginResolveError;
use betterlite_server_management::python_hooks::PythonHooks;
use rstest::rstest;
use tempfile::TempDir;

use super::super::RouterBootError;
use super::super::plugins::{BootPlugins, resolve_plugins};
use super::support::{BootEnv, config_from, environment, model, number, object, text};

const PLUGINS: &str = "class Drop:\n    def __init__(self, count):\n        self.count = count\n\n    async def run(self, context):\n        context.candidate_models = context.candidate_models[self.count:]\n        return context\n\n    async def classify(self, context):\n        return None\n\n\nnarrow = Drop(1)\nwide = Drop(0)\n";

const PINNED: &str = "    model_info:\n      id: tiered-id\n";

const PLAIN: &str = "  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n";

fn source(router_plugin: &str, tier_plugin: &str, info: &str) -> String {
    format!(
        "router_settings:\n  plugins: [{router_plugin}, b363_boot.wide]\nmodel_list:\n{PLAIN}  - model_name: tiered\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n        classifier_type: heuristic\n        plugins: [{tier_plugin}]\n        classifier_plugin: b363_boot.narrow\n        classifier_plugin_timeout_ms: 250\n{info}"
    )
}

fn folder() -> (TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("config.yaml");
    fs::write(&config, "model_list: []\n").unwrap();
    fs::write(folder.path().join("b363_boot.py"), PLUGINS).unwrap();
    (folder, config)
}

fn context() -> RoutingContext {
    RoutingContext {
        raw_messages: Vec::new(),
        structured_messages: Vec::new(),
        candidate_models: vec!["a".to_owned(), "b".to_owned()],
        metadata: JsonObject::new(),
        signals: JsonObject::new(),
    }
}

#[tokio::test]
async fn startup_installs_the_resolved_plugins_on_the_router() {
    let (_folder, path) = folder();
    let hooks = PythonHooks::new(Some(path.clone()));
    let mut config = config_from(&source("b363_boot.narrow", "b363_boot.narrow", PINNED));
    let resolved = resolve_plugins(&config, &hooks, Some(path.as_path()))
        .await
        .unwrap();
    assert!(resolved.tiers.first().unwrap().is_none());
    let env = BootEnv::new(environment(&[]));
    let cache = env.boot(&config_from("{}")).unwrap();
    env.run(&mut config, &cache, resolved).unwrap();
    let router = env.router().unwrap();
    assert_eq!(router.routing_plugins.len(), 2);
    // config order: narrow drops the first candidate, wide keeps both
    let first = router.routing_plugins[0].run(&context()).await.unwrap();
    let first_kept = parse_plugin_context(&first).unwrap().candidate_models;
    assert_eq!(first_kept, vec!["b".to_owned()]);
    let second = router.routing_plugins[1].run(&context()).await.unwrap();
    let second_kept = parse_plugin_context(&second).unwrap().candidate_models;
    assert_eq!(second_kept, vec!["a".to_owned(), "b".to_owned()]);
    let keys: Vec<&str> = router.tier_plugins.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["tiered-id"]);
    let tier = &router.tier_plugins["tiered-id"];
    assert_eq!(tier.plugins.len(), 1);
    let reply = tier.plugins[0].run(&context()).await.unwrap();
    let narrowed = parse_plugin_context(&reply).unwrap();
    assert_eq!(narrowed.candidate_models, vec!["b".to_owned()]);
    assert_eq!(tier.classifier_timeout, Duration::from_millis(250));
    let classifier = tier.classifier.as_ref().unwrap();
    let deadline = Duration::from_secs(5);
    let verdict = classifier.classify(&context(), deadline).await.unwrap();
    assert_eq!(verdict, Verdict::Declined);
    hooks.shutdown().await;
}

#[tokio::test]
async fn the_pinned_model_id_keys_a_tier_without_an_id() {
    let (_folder, path) = folder();
    let hooks = PythonHooks::new(Some(path.clone()));
    let mut config = config_from(&source("b363_boot.narrow", "b363_boot.narrow", ""));
    let resolved = resolve_plugins(&config, &hooks, Some(path.as_path()))
        .await
        .unwrap();
    let env = BootEnv::new(environment(&[]));
    let cache = env.boot(&config_from("{}")).unwrap();
    env.run(&mut config, &cache, resolved).unwrap();
    let pinned = config.model_list[1].model_info.id.clone().unwrap();
    let router = env.router().unwrap();
    let keys: Vec<&String> = router.tier_plugins.keys().collect();
    assert_eq!(keys, vec![&pinned]);
    hooks.shutdown().await;
}

// the deviation: plugins load before the deployment checks, so the plugin error is the one startup reports
#[tokio::test]
async fn a_plugin_error_comes_before_a_deployment_check_error() {
    let (_folder, path) = folder();
    let hooks = PythonHooks::new(Some(path.clone()));
    let mut config = config_from(&source("b363_boot.missing", "b363_boot.narrow", PINNED));
    let Some(ConfigValue::List(entries)) = config.document.values.get_mut("model_list") else {
        panic!("the raw model list is a list");
    };
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("max_agentic_loops", number(0)),
    ]);
    entries.push(model("loops", params));
    let Err(error) = resolve_plugins(&config, &hooks, Some(path.as_path())).await else {
        panic!("the missing plugin stops startup");
    };
    assert!(matches!(error, PluginResolveError::Load { .. }));
    let env = BootEnv::new(environment(&[]));
    let cache = env.boot(&config_from("{}")).unwrap();
    let Err(checked) = env.run(&mut config, &cache, BootPlugins::default()) else {
        panic!("the deployment check stops startup too");
    };
    assert!(matches!(checked, RouterBootError::Deployment(_)));
    hooks.shutdown().await;
}

#[tokio::test]
async fn a_config_without_plugins_needs_no_python() {
    let config = config_from(&format!("model_list:\n{PLAIN}"));
    let hooks = PythonHooks::new(None);
    let resolved = resolve_plugins(&config, &hooks, None).await.unwrap();
    assert!(resolved.router.is_empty());
    assert_eq!(resolved.tiers.len(), 1);
    assert!(resolved.tiers.first().unwrap().is_none());
}

// LiteLLM resolves each model_list entry's plugins before router_settings.plugins
#[rstest]
#[case::router_settings("b363_boot.missing", "b363_boot.narrow", "router_settings.plugins")]
#[case::complexity_first(
    "b363_boot.missing",
    "b363_boot.missing",
    "complexity_router_config.plugins on model 'tiered'"
)]
#[tokio::test]
async fn an_unresolvable_plugin_stops_startup(
    #[case] router_plugin: &str,
    #[case] tier_plugin: &str,
    #[case] expected: &str,
) {
    let (_folder, path) = folder();
    let hooks = PythonHooks::new(Some(path.clone()));
    let config = config_from(&source(router_plugin, tier_plugin, PINNED));
    let Err(error) = resolve_plugins(&config, &hooks, Some(path.as_path())).await else {
        panic!("startup stops on the plugin");
    };
    let PluginResolveError::Load { label, .. } = &error else {
        panic!("the plugin fails to load: {error}");
    };
    assert_eq!(label, expected);
    let boot = RouterBootError::from(error);
    assert!(boot.to_string().starts_with("could not resolve "));
    hooks.shutdown().await;
}

#![cfg(test)]

use std::error::Error as _;
use std::fs;
use std::path::PathBuf;
use std::slice;
use std::time::Duration;

use betterlite_pyhost::blocking_work::WorkError;
use betterlite_pyhost::call_error::CallError;
use betterlite_pyhost::hook_object::MethodCall;
use betterlite_pyhost::json_values::{JsonObject, JsonValue};

use betterlite_server_management::python_hooks::slots::HookSlot;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use rstest::rstest;
use tempfile::TempDir;

use super::interface::invalid_repr;
use super::{
    PluginConfig, PluginResolveError, resolve_classifier_plugin, resolve_complexity_plugins,
    resolve_routing_plugins,
};

const PLUGINS: &str = "class Routing:\n    async def run(self, context):\n        return context\n\nclass Classifier:\n    async def classify(self, context):\n        return context\n\nclass Sync:\n    def run(self, context):\n        return context\n    def classify(self, context):\n        return context\n    def __repr__(self):\n        return 'sync-plugin'\n\nrouting = Routing()\nclassifier = Classifier()\nsync = Sync()\nbad = 42\n";

fn fixture(module: &str, source: &str) -> (TempDir, PathBuf, PythonHooks) {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("config.yaml");
    fs::write(&config, "model_list: []\n").unwrap();
    fs::write(folder.path().join(format!("{module}.py")), source).unwrap();
    let hooks = PythonHooks::new(Some(config.clone()));
    (folder, config, hooks)
}

#[tokio::test]
async fn routing_keeps_order_and_slots() {
    let (_folder, config, hooks) = fixture("b8587_order", PLUGINS);
    let paths = vec![
        "b8587_order.routing".to_owned(),
        "b8587_order.Routing".to_owned(),
        "b8587_order.routing".to_owned(),
    ];
    let loaded = resolve_routing_plugins(
        Some(&hooks),
        &paths,
        Some(&config),
        "router_settings.plugins",
    )
    .await
    .unwrap();
    assert_eq!(
        loaded.iter().map(|hook| &hook.value).collect::<Vec<_>>(),
        paths.iter().collect::<Vec<_>>()
    );
    assert_eq!(loaded.len(), 3);
    assert!(
        loaded
            .iter()
            .all(|hook| hook.slot == HookSlot::RoutingPlugin)
    );
    hooks.shutdown().await;
}

#[rstest]
#[case::missing("bad", "42")]
#[case::sync("sync", "sync-plugin")]
#[tokio::test]
async fn routing_requires_async(#[case] attr: &str, #[case] repr: &str) {
    let (_folder, config, hooks) = fixture("b8587_bad_routing", PLUGINS);
    let path = format!("b8587_bad_routing.{attr}");
    let Err(error) = resolve_routing_plugins(
        Some(&hooks),
        slice::from_ref(&path),
        Some(&config),
        "router_settings.plugins",
    )
    .await
    else {
        panic!("invalid routing plugin accepted")
    };
    assert!(matches!(
        &error,
        PluginResolveError::NotRoutingPlugin { .. }
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "router_settings.plugins entry '{path}' resolved to {repr}, which does not implement the RoutingPlugin interface (an async `run(context)` method). Fix the referenced module before starting the proxy."
        )
    );
    hooks.shutdown().await;
}

#[rstest]
#[case::missing("bad", "42")]
#[case::sync("sync", "sync-plugin")]
#[tokio::test]
async fn classifier_requires_async(#[case] attr: &str, #[case] repr: &str) {
    let (_folder, config, hooks) = fixture("b8587_bad_classifier", PLUGINS);
    let path = format!("b8587_bad_classifier.{attr}");
    let Err(error) =
        resolve_classifier_plugin(Some(&hooks), &path, Some(&config), "classifier_plugin").await
    else {
        panic!("invalid classifier accepted")
    };
    assert!(matches!(
        &error,
        PluginResolveError::NotClassifierPlugin { .. }
    ));
    assert_eq!(
        error.to_string(),
        format!(
            "classifier_plugin entry '{path}' resolved to {repr}, which does not implement the ClassifierPlugin interface (an async `classify(context)` method). Fix the referenced module before starting the proxy."
        )
    );
    hooks.shutdown().await;
}

#[tokio::test]
async fn missing_host_names_key() {
    let Err(routing) =
        resolve_routing_plugins(None, &[String::new()], None, "router_settings.plugins").await
    else {
        panic!("path accepted without host")
    };
    assert!(
        matches!(&routing, PluginResolveError::PythonHostMissing { label } if label == "router_settings.plugins")
    );
    assert!(routing.to_string().contains("router_settings.plugins"));
    let Err(classifier) = resolve_classifier_plugin(None, "", None, "classifier_plugin").await
    else {
        panic!("path accepted without host")
    };
    assert!(
        matches!(&classifier, PluginResolveError::PythonHostMissing { label } if label == "classifier_plugin")
    );
    assert!(classifier.to_string().contains("classifier_plugin"));
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(Vec::new()))]
#[tokio::test]
async fn no_paths_needs_no_host(#[case] plugins: Option<Vec<String>>) {
    let config = PluginConfig {
        plugins,
        classifier_plugin: None,
    };
    let resolved = resolve_complexity_plugins(None, "model", &config, None)
        .await
        .unwrap();
    assert!(resolved.plugins.is_empty());
    assert!(resolved.classifier.is_none());
    assert!(
        resolve_routing_plugins(None, &[], None, "router_settings.plugins")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn complexity_loads_both_slots() {
    let (_folder, path, hooks) = fixture("b8587_complexity", PLUGINS);
    let config = PluginConfig {
        plugins: Some(vec!["b8587_complexity.routing".to_owned()]),
        classifier_plugin: Some("b8587_complexity.classifier".to_owned()),
    };
    let resolved = resolve_complexity_plugins(Some(&hooks), "model", &config, Some(&path))
        .await
        .unwrap();
    assert_eq!(resolved.plugins.len(), 1);
    assert_eq!(
        resolved.plugins.first().unwrap().value,
        "b8587_complexity.routing"
    );
    let classifier = resolved.classifier.unwrap();
    assert_eq!(classifier.slot, HookSlot::ClassifierPlugin);
    assert_eq!(classifier.value, "b8587_complexity.classifier");
    hooks.shutdown().await;
}

#[rstest]
#[case::routing(Some(vec!["bad".to_owned()]), None, "plugins")]
#[case::classifier(None, Some("bad".to_owned()), "classifier_plugin")]
#[tokio::test]
async fn complexity_labels_model(
    #[case] plugins: Option<Vec<String>>,
    #[case] classifier_plugin: Option<String>,
    #[case] key: &str,
) {
    let config = PluginConfig {
        plugins,
        classifier_plugin,
    };
    let Err(error) = resolve_complexity_plugins(None, "my-model", &config, None).await else {
        panic!("path accepted without host")
    };
    assert_eq!(
        error.to_string(),
        format!("complexity_router_config.{key} on model 'my-model' requires the Python host")
    );
}

#[tokio::test]
async fn load_failure_keeps_source() {
    let (_folder, config, hooks) = fixture("b8587_load_error", PLUGINS);
    let Err(error) = resolve_classifier_plugin(
        Some(&hooks),
        "b8587_missing.plugin",
        Some(&config),
        "classifier_plugin",
    )
    .await
    else {
        panic!("missing module loaded")
    };
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<Box<HooksError>>()
        .unwrap()
        .as_ref();
    assert!(
        matches!(source, HooksError::Load { slot: "classifier_plugin", value, .. } if value == "b8587_missing.plugin")
    );
    assert!(error.to_string().contains("classifier_plugin"));
    assert!(
        matches!(&error, PluginResolveError::Load { config_path: Some(actual), .. } if actual == &config)
    );
    hooks.shutdown().await;
}

#[tokio::test]
async fn loads_all_before_validation() {
    let (_folder, config, hooks) = fixture("b8587_preload", PLUGINS);
    let paths = vec![
        "b8587_preload.bad".to_owned(),
        "b8587_missing.plugin".to_owned(),
    ];
    let Err(error) = resolve_routing_plugins(
        Some(&hooks),
        &paths,
        Some(&config),
        "router_settings.plugins",
    )
    .await
    else {
        panic!("missing module loaded")
    };
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<Box<HooksError>>()
        .unwrap()
        .as_ref();
    assert!(matches!(
        source,
        HooksError::Load {
            slot: "routing_plugin",
            ..
        }
    ));
    hooks.shutdown().await;
}

#[tokio::test]
async fn inspection_failure_keeps_cause() {
    let (_folder, config, hooks) = fixture(
        "b8587_repr_error",
        "class Broken:\n    def __repr__(self):\n        raise ValueError('repr failed')\nbroken = Broken()\n",
    );
    let Err(error) = resolve_classifier_plugin(
        Some(&hooks),
        "b8587_repr_error.broken",
        Some(&config),
        "classifier_plugin",
    )
    .await
    else {
        panic!("broken repr accepted")
    };
    assert!(error.source().unwrap().to_string().contains("repr failed"));
    hooks.shutdown().await;
}

#[tokio::test]
async fn returned_handles_are_usable() {
    let (_folder, config, hooks) = fixture("b8587_handle", PLUGINS);
    let loaded = resolve_classifier_plugin(
        Some(&hooks),
        "b8587_handle.classifier",
        Some(&config),
        "classifier_plugin",
    )
    .await
    .unwrap();
    let result = loaded
        .object
        .call_method(
            &loaded.host,
            &loaded.tracker,
            Duration::from_secs(5),
            MethodCall {
                name: "classify",
                args: vec![JsonValue::from("context")],
                kwargs: JsonObject::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(result, JsonValue::from("context"));
    hooks.shutdown().await;
}

#[tokio::test]
async fn inspection_worker_keeps_cause() {
    let (_folder, config, hooks) = fixture("b8587_stopped", PLUGINS);
    let loaded = resolve_classifier_plugin(
        Some(&hooks),
        "b8587_stopped.classifier",
        Some(&config),
        "classifier_plugin",
    )
    .await
    .unwrap();
    hooks.shutdown().await;
    let error = invalid_repr(&loaded, "classify").await.unwrap_err();
    assert!(
        matches!(&error, PluginResolveError::Inspect { path, .. } if path == "b8587_stopped.classifier")
    );
    assert!(matches!(
        error
            .source()
            .unwrap()
            .downcast_ref::<Box<CallError>>()
            .unwrap()
            .as_ref(),
        CallError::Work(WorkError::ShuttingDown)
    ));
}

#[tokio::test]
async fn valid_method_skips_repr() {
    let (_folder, config, hooks) = fixture(
        "b8587_no_repr",
        "class Valid:\n    async def classify(self, context):\n        return context\n    def __repr__(self):\n        raise ValueError('must not inspect repr')\nvalid = Valid()\n",
    );
    let loaded = resolve_classifier_plugin(
        Some(&hooks),
        "b8587_no_repr.valid",
        Some(&config),
        "classifier_plugin",
    )
    .await
    .unwrap();
    assert_eq!(loaded.value, "b8587_no_repr.valid");
    hooks.shutdown().await;
}

#[tokio::test]
async fn async_callable_is_not_method() {
    let (_folder, config, hooks) = fixture(
        "b8587_callable",
        "class Callable:\n    async def __call__(self, context):\n        return context\nclass Plugin:\n    classify = Callable()\n    def __repr__(self):\n        return 'callable-plugin'\nplugin = Plugin()\n",
    );
    let Err(error) = resolve_classifier_plugin(
        Some(&hooks),
        "b8587_callable.plugin",
        Some(&config),
        "classifier_plugin",
    )
    .await
    else {
        panic!("async callable accepted as coroutine function")
    };
    assert!(
        matches!(&error, PluginResolveError::NotClassifierPlugin { repr, .. } if repr == "callable-plugin")
    );
    hooks.shutdown().await;
}

#[tokio::test]
async fn imports_have_ordered_effects() {
    let (folder, config, hooks) = fixture(
        "b8587_import_first",
        "from pathlib import Path\nmarker = Path(__file__).with_name('imports.log')\nmarker.write_text('first')\nclass Plugin:\n    async def run(self, context):\n        return context\nplugin = Plugin()\n",
    );
    fs::write(folder.path().join("b8587_import_second.py"), "from pathlib import Path\nmarker = Path(__file__).with_name('imports.log')\nmarker.write_text(marker.read_text() + ',second')\nclass Plugin:\n    async def run(self, context):\n        return context\nplugin = Plugin()\n").unwrap();
    let paths = vec![
        "b8587_import_first.plugin".to_owned(),
        "b8587_import_second.plugin".to_owned(),
    ];
    let loaded = resolve_routing_plugins(
        Some(&hooks),
        &paths,
        Some(&config),
        "router_settings.plugins",
    )
    .await
    .unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(
        fs::read_to_string(folder.path().join("imports.log")).unwrap(),
        "first,second"
    );
    hooks.shutdown().await;
}

#[tokio::test]
async fn validates_later_entries() {
    let (_folder, config, hooks) = fixture("b8587_later", PLUGINS);
    let paths = vec![
        "b8587_later.routing".to_owned(),
        "b8587_later.sync".to_owned(),
    ];
    let Err(error) = resolve_routing_plugins(
        Some(&hooks),
        &paths,
        Some(&config),
        "router_settings.plugins",
    )
    .await
    else {
        panic!("second invalid plugin accepted")
    };
    assert!(
        matches!(error, PluginResolveError::NotRoutingPlugin { path, .. } if path == "b8587_later.sync")
    );
    hooks.shutdown().await;
}

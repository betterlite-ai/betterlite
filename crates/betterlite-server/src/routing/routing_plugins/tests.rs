#![cfg(test)]

use std::fs;
use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::routing_plugins::error::PluginCallError;
use betterlite_router::routing_plugins::{
    ClassifierPlugin as _, RoutingContext, RoutingPlugin as _, Verdict, parse_plugin_context,
};
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::HookSlot;
use rstest::rstest;
use serde_json::Number;
use tempfile::TempDir;

use super::PythonPlugin;

const PLUGINS: &str = "import asyncio\nimport concurrent.futures\n\n\nclass Narrow:\n    async def run(self, context):\n        context.candidate_models = [m for m in context.candidate_models if m != 'b']\n        context.signals['messages'] = len(context.raw_messages)\n        return context\n\n    async def classify(self, context):\n        return context.candidate_models[0]\n\n\nclass Answer:\n    def __init__(self, value):\n        self.value = value\n\n    async def classify(self, context):\n        return self.value\n\n\nclass Raises:\n    async def run(self, context):\n        raise ValueError('the prompt was: secret')\n\n    async def classify(self, context):\n        raise ValueError('the prompt was: secret')\n\n\nclass CancelledError(Exception):\n    pass\n\n\nclass RequestStopped(asyncio.CancelledError):\n    pass\n\n\nclass Cancels:\n    def __init__(self, error):\n        self.error = error\n\n    async def run(self, context):\n        raise self.error()\n\n    async def classify(self, context):\n        raise self.error()\n\n\nclass Hangs:\n    async def classify(self, context):\n        await asyncio.sleep(60)\n\n\nnarrow = Narrow()\ndeclines = Answer(None)\nnumber = Answer(7)\nraises = Raises()\ncancels = Cancels(asyncio.CancelledError)\nsubclass = Cancels(RequestStopped)\nunrelated = Cancels(CancelledError)\nworker = Cancels(concurrent.futures.CancelledError)\nhangs = Hangs()\n";

const DEADLINE: Duration = Duration::from_secs(5);

async fn plugin(name: &str, slot: HookSlot) -> (TempDir, PythonHooks, PythonPlugin) {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("config.yaml");
    fs::write(&config, "model_list: []\n").unwrap();
    fs::write(folder.path().join("b363_plugins.py"), PLUGINS).unwrap();
    let hooks = PythonHooks::new(Some(config));
    let path = format!("b363_plugins.{name}");
    let hook = hooks.load_hook(slot, &path).await.unwrap();
    (folder, hooks, PythonPlugin { hook })
}

fn context() -> RoutingContext {
    let message = JsonObject::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text("hello".to_owned())),
    ]);
    RoutingContext {
        raw_messages: vec![message.clone()],
        structured_messages: vec![message],
        candidate_models: vec!["a".to_owned(), "b".to_owned()],
        metadata: JsonObject::new(),
        signals: JsonObject::new(),
    }
}

#[tokio::test]
async fn python_plugin_run_returns_the_plugin_context() {
    let (_folder, hooks, adapter) = plugin("narrow", HookSlot::RoutingPlugin).await;
    let reply = adapter.run(&context()).await.unwrap();
    let mut expected = context();
    expected.candidate_models = vec!["a".to_owned()];
    let count = Json::Number(Number::from(1_u32));
    expected.signals.insert("messages".to_owned(), count);
    assert_eq!(parse_plugin_context(&reply).unwrap(), expected);
    hooks.shutdown().await;
}

#[rstest]
#[case::tier("narrow", Verdict::Tier("a".to_owned()))]
#[case::declined("declines", Verdict::Declined)]
#[case::not_text("number", Verdict::NotText { type_name: "int".to_owned() })]
#[tokio::test]
async fn python_plugin_classify_reads_the_verdict(#[case] name: &str, #[case] expected: Verdict) {
    let (_folder, hooks, adapter) = plugin(name, HookSlot::ClassifierPlugin).await;
    let verdict = adapter.classify(&context(), DEADLINE).await.unwrap();
    assert_eq!(verdict, expected);
    hooks.shutdown().await;
}

#[rstest]
#[case::run_raises("raises", false, PluginCallError::Raised { class: "builtins.ValueError".to_owned() })]
#[case::classify_raises("raises", true, PluginCallError::Raised { class: "builtins.ValueError".to_owned() })]
#[case::run_cancelled("cancels", false, PluginCallError::Cancelled)]
#[case::classify_cancelled("cancels", true, PluginCallError::Cancelled)]
#[case::asyncio_subclass("subclass", true, PluginCallError::Cancelled)]
#[case::worker_cancelled("worker", true, PluginCallError::Raised { class: "concurrent.futures._base.CancelledError".to_owned() })]
#[case::unrelated_name("unrelated", true, PluginCallError::Raised { class: "b363_plugins.CancelledError".to_owned() })]
#[case::routing_worker_cancelled("worker", false, PluginCallError::Raised { class: "concurrent.futures._base.CancelledError".to_owned() })]
#[case::classify_hangs("hangs", true, PluginCallError::TimedOut)]
#[tokio::test]
async fn python_plugin_failures_keep_only_the_class(
    #[case] name: &str,
    #[case] classify: bool,
    #[case] expected: PluginCallError,
) {
    let slot = if classify {
        HookSlot::ClassifierPlugin
    } else {
        HookSlot::RoutingPlugin
    };
    let (_folder, hooks, adapter) = plugin(name, slot).await;
    let error = if classify {
        adapter
            .classify(&context(), Duration::from_millis(200))
            .await
            .unwrap_err()
    } else {
        adapter.run(&context()).await.unwrap_err()
    };
    assert_eq!(error, expected);
    hooks.shutdown().await;
}

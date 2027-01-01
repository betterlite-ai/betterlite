#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;

use super::FilterRuntimeCell;
use crate::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterConfig, SemanticToolFilterHook,
    SemanticToolFilterSettings, SemanticToolIndex,
};
use crate::hooks::semantic_filter_proxy::SemanticFilterSlot;
use crate::hooks::semantic_filter_proxy::startup::start_semantic_filter;
use crate::hooks::semantic_filter_proxy::tests::capture;

const FAILED_BUILD: &str = "Failed to initialize MCP semantic tool filter: embedding failed";
const NO_HOOK: &str = "Semantic tool filter hook was configured but failed to initialize";
const EXPANDED: &str = r#"[{"name":"expanded"}]"#;

struct BuiltIndex;

#[async_trait]
impl SemanticToolIndex for BuiltIndex {
    fn extract_user_query(&self, _messages: &[JsonValue]) -> String {
        String::from("built query")
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        Ok(vec![String::from("kept")])
    }

    async fn indexes_tool(&self, name: &str) -> bool {
        name == "kept"
    }

    async fn is_ready(&self) -> bool {
        true
    }
}

// builds answer in the order asked; a model named "broken" fails its build
#[derive(Default)]
struct ScriptedRuntime {
    built: Mutex<Vec<String>>,
}

#[async_trait]
impl SemanticFilterRuntime for ScriptedRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        let model = settings.embedding_model.clone();
        self.built.lock().unwrap().push(model.clone());
        if model == "broken" {
            return Err(SemanticFilterError::Failed(String::from(
                "embedding failed",
            )));
        }
        Ok(Arc::new(BuiltIndex))
    }

    async fn expand_mcp_tools(
        &self,
        _tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        Ok(serde_json::from_str(EXPANDED).unwrap())
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        names
    }
}

fn config(model: &str) -> SemanticToolFilterConfig {
    SemanticToolFilterConfig {
        enabled: Some(true),
        embedding_model: Some(model.to_owned()),
        top_k: None,
        similarity_threshold: None,
    }
}

async fn started(slot: &SemanticFilterSlot, model: &str) {
    let cell: Arc<dyn SemanticFilterRuntime> = Arc::<FilterRuntimeCell>::clone(&slot.runtime);
    start_semantic_filter(Some(&config(model)), Some(&cell), slot).await;
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn names(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[tokio::test]
async fn waiting_build_registers_a_hook_that_passes_every_named_tool() {
    let slot = SemanticFilterSlot::default();
    started(&slot, "embed").await;
    let hook = slot.current().unwrap();
    let messages: Vec<JsonValue> =
        serde_json::from_str(r#"[{"role":"user","content":"weather"}]"#).unwrap();
    assert_eq!(hook.index.extract_user_query(&messages), "");
    let tools: Vec<JsonValue> =
        serde_json::from_str(r#"[{"name":"weather"},{"name":""},"bare"]"#).unwrap();
    let kept = hook.index.filter_tool_names("weather", &tools).await;
    assert_eq!(kept.unwrap(), vec![String::from("weather")]);
    assert!(!hook.index.indexes_tool("kept").await);
    assert!(!hook.index.is_ready().await);
}

#[tokio::test]
async fn install_fills_the_waiting_index() {
    let slot = SemanticFilterSlot::default();
    started(&slot, "embed").await;
    let runtime = Arc::new(ScriptedRuntime::default());
    let installed: Arc<dyn SemanticFilterRuntime> = Arc::<ScriptedRuntime>::clone(&runtime);
    slot.runtime.install(installed, &slot).await;
    let hook = slot.current().unwrap();
    assert!(hook.index.is_ready().await);
    assert!(hook.index.indexes_tool("kept").await);
    assert_eq!(hook.index.extract_user_query(&[]), "built query");
    let kept = hook.index.filter_tool_names("weather", &[]).await;
    assert_eq!(kept.unwrap(), vec![String::from("kept")]);
    assert_eq!(*runtime.built.lock().unwrap(), vec![String::from("embed")]);
}

#[tokio::test]
async fn install_removes_the_hook_of_a_failed_build() {
    let slot = SemanticFilterSlot::default();
    started(&slot, "broken").await;
    assert!(slot.current().is_some());
    let (logs, guard) = capture();
    let runtime: Arc<dyn SemanticFilterRuntime> = Arc::new(ScriptedRuntime::default());
    slot.runtime.install(runtime, &slot).await;
    drop(guard);
    assert!(slot.current().is_none());
    let text = logs.text();
    assert!(text.contains(FAILED_BUILD), "{text}");
    assert!(text.contains(NO_HOOK), "{text}");
}

#[tokio::test]
async fn install_runs_every_build_in_order_and_keeps_a_later_hook() {
    let slot = SemanticFilterSlot::default();
    started(&slot, "broken").await;
    let _removed = slot.remove_all();
    started(&slot, "embed").await;
    let later = slot.current().unwrap();
    let runtime = Arc::new(ScriptedRuntime::default());
    let installed: Arc<dyn SemanticFilterRuntime> = Arc::<ScriptedRuntime>::clone(&runtime);
    let (logs, guard) = capture();
    slot.runtime.install(installed, &slot).await;
    drop(guard);
    let text = logs.text();
    assert!(text.contains(FAILED_BUILD), "{text}");
    assert!(!text.contains(NO_HOOK), "{text}");
    let kept = slot.current().unwrap();
    assert!(Arc::ptr_eq(&kept, &later));
    assert!(kept.index.is_ready().await);
    let built = runtime.built.lock().unwrap().clone();
    assert_eq!(built, vec![String::from("broken"), String::from("embed")]);
}

#[tokio::test]
async fn ready_cell_forwards_every_call() {
    let slot = SemanticFilterSlot::default();
    let runtime = Arc::new(ScriptedRuntime::default());
    let installed: Arc<dyn SemanticFilterRuntime> = Arc::<ScriptedRuntime>::clone(&runtime);
    slot.runtime.install(installed, &slot).await;
    started(&slot, "embed").await;
    let hook = slot.current().unwrap();
    assert!(hook.index.is_ready().await);
    assert_eq!(*runtime.built.lock().unwrap(), vec![String::from("embed")]);
    let cell = &slot.runtime;
    let expanded = cell.expand_mcp_tools(&[], &caller()).await.unwrap();
    let answered: Vec<JsonValue> = serde_json::from_str(EXPANDED).unwrap();
    assert_eq!(expanded, answered);
    let served = cell.served_mcp_names(names(&["alpha"])).await;
    assert_eq!(served, names(&["alpha"]));
}

#[tokio::test]
async fn ready_cell_answers_a_failed_build_without_a_hook() {
    let slot = SemanticFilterSlot::default();
    let runtime: Arc<dyn SemanticFilterRuntime> = Arc::new(ScriptedRuntime::default());
    slot.runtime.install(runtime, &slot).await;
    started(&slot, "broken").await;
    assert!(slot.current().is_none());
}

#[tokio::test]
async fn waiting_cell_refuses_expansion_and_serves_no_names() {
    let cell = FilterRuntimeCell::default();
    let error = cell.expand_mcp_tools(&[], &caller()).await.unwrap_err();
    assert!(matches!(error, SemanticFilterError::Failed(_)));
    assert!(cell.served_mcp_names(names(&["alpha"])).await.is_empty());
}

#[tokio::test]
async fn failed_cell_removes_waiting_hooks_and_answers_its_reason() {
    let slot = SemanticFilterSlot::default();
    started(&slot, "embed").await;
    slot.runtime
        .fail(String::from("router calls failed"), &slot);
    assert!(slot.current().is_none());
    let reason = SemanticFilterError::Failed(String::from("router calls failed"));
    let settings = config("embed").resolve();
    let built = slot.runtime.build_index(&settings).await;
    assert_eq!(built.err(), Some(reason.clone()));
    let expanded = slot.runtime.expand_mcp_tools(&[], &caller()).await;
    assert_eq!(expanded.err(), Some(reason));
    assert!(
        slot.runtime
            .served_mcp_names(names(&["alpha"]))
            .await
            .is_empty()
    );
    started(&slot, "embed").await;
    assert!(slot.current().is_none());
}

#[tokio::test]
async fn hook_holds_the_cell_as_its_runtime() {
    let slot = SemanticFilterSlot::default();
    started(&slot, "embed").await;
    let hook: Arc<SemanticToolFilterHook> = slot.current().unwrap();
    let cell: Arc<dyn SemanticFilterRuntime> = Arc::<FilterRuntimeCell>::clone(&slot.runtime);
    assert!(Arc::ptr_eq(&hook.runtime, &cell));
}

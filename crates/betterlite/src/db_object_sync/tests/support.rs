#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_db::search_tools::convert::tool::SearchTool as StoredSearchTool;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::{PromptInfo, PromptLiteLLMParams, PromptSpec};
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::methods::PromptRegistryMutation as _;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::{PromptRow, PromptRowJson};
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use tokio::sync::{Mutex, RwLock};

use crate::boot_registries::test_support::{loaded_config, mcp_registry};
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::config_boot::test_support::secret_lookup;
use crate::db_config_overlay::state::{OverlayState, RuntimeEffect, RuntimeSink, settings_mapping};
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::ports::{DbObjectStore, DbObjectStoreError, McpSync};
use crate::db_object_sync::prompts::Prompts;

#[must_use]
pub(crate) fn json_value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("json value")
}

// serde_json's json! builds through serde_json::Map, which clippy.toml disallows; this one parses the token text, so its tokens stay JSON literals
macro_rules! json {
    ($($part:tt)+) => {
        $crate::db_object_sync::tests::support::json_value(stringify!($($part)+))
    };
}
pub(crate) use json;

#[derive(Default)]
pub(crate) struct FakeState {
    pub(crate) calls: Vec<&'static str>,
    pub(crate) failing: BTreeSet<&'static str>,
    pub(crate) agents: Vec<AgentResponse>,
    pub(crate) vector_stores: Vec<LiteLlmManagedVectorStore>,
    pub(crate) vector_indexes: Vec<LiteLlmManagedVectorStoreIndex>,
    pub(crate) prompts: Vec<PromptRow>,
    pub(crate) search_tools: Vec<StoredSearchTool>,
    pub(crate) config_param: Option<JsonValue>,
    pub(crate) param_names: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct FakeStore(Arc<StdMutex<FakeState>>, Arc<McpRegistry>);

#[async_trait]
impl McpSync for FakeStore {
    fn registry(&self) -> &Arc<McpRegistry> {
        &self.1
    }

    async fn backfill_flows(&self) -> Result<(), DbObjectStoreError> {
        self.record("mcp_flows")
    }

    async fn heal_issuers(&self) -> Result<(), DbObjectStoreError> {
        self.record("mcp_issuers")
    }

    async fn reload(&self) -> Result<(), DbObjectStoreError> {
        self.record("mcp_rows")
    }
}

impl FakeStore {
    fn state(&self) -> MutexGuard<'_, FakeState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn record(&self, name: &'static str) -> Result<(), DbObjectStoreError> {
        let failing = {
            let mut state = self.state();
            state.calls.push(name);
            state.failing.contains(name)
        };
        if failing {
            return Err(DbObjectStoreError {
                source: Box::from(format!("{name} failed")),
            });
        }
        Ok(())
    }

    #[must_use]
    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.state().calls.clone()
    }

    #[must_use]
    pub(crate) fn param_names(&self) -> Vec<String> {
        self.state().param_names.clone()
    }

    pub(crate) fn fail(&self, name: &'static str) {
        self.state().failing.insert(name);
    }

    pub(crate) fn seed_agents(&self, agents: Vec<AgentResponse>) {
        self.state().agents = agents;
    }

    pub(crate) fn seed_vector_stores(&self, stores: Vec<LiteLlmManagedVectorStore>) {
        self.state().vector_stores = stores;
    }

    pub(crate) fn seed_vector_indexes(&self, indexes: Vec<LiteLlmManagedVectorStoreIndex>) {
        self.state().vector_indexes = indexes;
    }

    pub(crate) fn seed_prompts(&self, rows: Vec<PromptRow>) {
        self.state().prompts = rows;
    }

    pub(crate) fn seed_search_tools(&self, tools: Vec<StoredSearchTool>) {
        self.state().search_tools = tools;
    }

    pub(crate) fn set_config_param(&self, value: Option<JsonValue>) {
        self.state().config_param = value;
    }
}

#[async_trait]
impl DbObjectStore for FakeStore {
    fn mcp(&self) -> Option<&dyn McpSync> {
        Some(self)
    }

    async fn sync_guardrails_from_db(&self) {
        let _recorded = self.record("guardrails");
    }

    async fn sync_policies_from_db(&self) -> Result<(), DbObjectStoreError> {
        self.record("policies")
    }

    async fn sync_attachments_from_db(&self) -> Result<(), DbObjectStoreError> {
        self.record("attachments")
    }

    async fn vector_stores_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStore>, DbObjectStoreError> {
        self.record("vector_stores")?;
        Ok(self.state().vector_stores.clone())
    }

    async fn vector_indexes_from_db(
        &self,
    ) -> Result<Vec<LiteLlmManagedVectorStoreIndex>, DbObjectStoreError> {
        self.record("vector_store_indexes")?;
        Ok(self.state().vector_indexes.clone())
    }

    async fn get_all_agents_from_db(&self) -> Result<Vec<AgentResponse>, DbObjectStoreError> {
        self.record("agents")?;
        Ok(self.state().agents.clone())
    }

    async fn initialize_pass_through(&self) -> Result<(), DbObjectStoreError> {
        self.record("pass_through")
    }

    async fn get_all_prompts_from_db(&self) -> Result<Vec<PromptRow>, DbObjectStoreError> {
        self.record("prompts")?;
        Ok(self.state().prompts.clone())
    }

    async fn get_all_search_tools_from_db(
        &self,
    ) -> Result<Vec<StoredSearchTool>, DbObjectStoreError> {
        self.record("search_tools")?;
        Ok(self.state().search_tools.clone())
    }

    async fn sync_tool_policy_from_db(&self) -> Result<(), DbObjectStoreError> {
        self.record("tool_policy")
    }

    async fn reload_beta_headers(&self) {
        let _recorded = self.record("beta_headers");
    }

    async fn reload_sso_settings(&self) {
        let _recorded = self.record("sso");
    }

    async fn reload_cache_settings(&self) {
        let _recorded = self.record("cache");
    }

    async fn reload_semantic_filter(&self) {
        let _recorded = self.record("semantic");
    }

    async fn reload_websearch_interception(&self) {
        let _recorded = self.record("websearch");
    }

    async fn reload_vault_config(&self) {
        let _recorded = self.record("vault");
    }

    async fn reload_cyberark_config(&self) {
        let _recorded = self.record("cyberark");
    }

    async fn get_config_param(&self, name: &str) -> Result<Option<JsonValue>, DbObjectStoreError> {
        self.state().param_names.push(name.to_owned());
        self.record("config_param")?;
        Ok(self.state().config_param.clone())
    }
}

#[derive(Clone, Default)]
pub(crate) struct RecordingRuntime(Arc<StdMutex<Vec<RuntimeEffect>>>);

impl RecordingRuntime {
    #[must_use]
    pub(crate) fn effects(&self) -> Vec<RuntimeEffect> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RuntimeSink for RecordingRuntime {
    fn apply(&self, effect: RuntimeEffect) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(effect);
    }
}

#[derive(Clone, Default)]
pub(crate) struct CallbackCalls(Arc<StdMutex<Vec<String>>>);

impl CallbackCalls {
    #[must_use]
    pub(crate) fn calls(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn push(&self, call: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.to_owned());
    }

    pub(crate) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

pub(crate) struct RecordingCallbacks {
    pub(crate) calls: CallbackCalls,
}

impl PromptCallbackManager for RecordingCallbacks {
    fn add_litellm_callback(&mut self, _callback: &PromptManagementClient) {
        self.calls.push("add");
    }

    fn remove_callback_from_all_lists(&mut self, _callback: &PromptManagementClient) {
        self.calls.push("remove");
    }
}

pub(crate) struct Fixture {
    pub(crate) sync: DbObjectSync,
    pub(crate) store: FakeStore,
    pub(crate) runtime: RecordingRuntime,
    pub(crate) callbacks: CallbackCalls,
    pub(crate) router: Option<Arc<SearchToolList>>,
}

impl Fixture {
    #[must_use]
    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.store.calls()
    }

    #[must_use]
    pub(crate) fn router_names(&self) -> Vec<String> {
        let Some(router) = &self.router else {
            return Vec::new();
        };
        router
            .entries()
            .iter()
            .map(|entry| entry.search_tool_name.clone().unwrap_or_default())
            .collect()
    }

    pub(crate) async fn set_snapshot(&self, config: BTreeMap<String, JsonValue>) {
        let live = self.sync.overlay.lock().await.live_config();
        let mut held = live.lock().await;
        held.replace_snapshot(&config);
        drop(held);
    }

    pub(crate) async fn set_environment(&self, environment: BTreeMap<String, String>) {
        *self.sync.environment.lock().await = environment;
    }

    pub(crate) async fn litellm_setting(&self, key: &str) -> Option<JsonValue> {
        let state = self.sync.overlay.lock().await;
        let live = state.live_config();
        let held = live.lock().await;
        let value = held.litellm_settings.get(key).cloned();
        drop(held);
        drop(state);
        value
    }

    pub(crate) async fn seed_litellm_row(&self, values: BTreeMap<String, JsonValue>) {
        let state = self.sync.overlay.lock().await;
        let live = state.live_config();
        let mut held = live.lock().await;
        held.litellm_settings
            .apply_db_row(DbRow::LitellmSettings, values);
        drop(held);
        drop(state);
    }

    pub(crate) async fn seed_prompt_spec(&self, spec: PromptSpec) {
        let mut registry = self.sync.prompts.registry.write().await;
        let mut callbacks = self.sync.prompts.callbacks.lock().await;
        let _registered = registry.initialize_prompt(&spec, None, &mut *callbacks);
        drop(callbacks);
        drop(registry);
        self.callbacks.clear();
    }

    pub(crate) async fn registry_keys(&self) -> Vec<String> {
        let registry = self.sync.prompts.registry.read().await;
        registry.in_memory_prompts.keys().cloned().collect()
    }

    pub(crate) fn poison_agent_config(&self) {
        let entries =
            vec![serde_json::from_value::<Json>(json!({"agent_name": 7})).expect("entry")];
        let _failed = self.sync.agents.load_agents_from_config(Some(&entries));
    }
}

// which of the two optional ports a fixture gets, so no builder takes two bools
#[derive(Clone, Copy)]
enum Wiring {
    All,
    WithoutRouter,
    WithoutDatabase,
}

#[must_use]
pub(crate) fn fixture(general: &JsonValue) -> Fixture {
    build(general, Wiring::All)
}

#[must_use]
pub(crate) fn fixture_without_router(general: &JsonValue) -> Fixture {
    build(general, Wiring::WithoutRouter)
}

#[must_use]
pub(crate) fn fixture_without_database(general: &JsonValue) -> Fixture {
    build(general, Wiring::WithoutDatabase)
}

fn build_overlay(general: &JsonValue, runtime: Arc<dyn RuntimeSink>) -> OverlayState {
    let mut config = ProxyConfigState::new(PathBuf::from("/etc/betterlite/config.yaml"), true);
    config
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, settings_mapping(Some(general)));
    OverlayState {
        policy: Arc::new(RunningSettings::from(&config)),
        config: Arc::new(Mutex::new(config)),
        secrets: RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None))),
        runtime,
        startup_pass_through: Vec::new(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    }
}

fn build_prompts(callbacks: CallbackCalls) -> Prompts {
    let callback_port: Arc<Mutex<dyn PromptCallbackManager + Send>> =
        Arc::new(Mutex::new(RecordingCallbacks { calls: callbacks }));
    Prompts {
        registry: Arc::new(RwLock::new(InMemoryPromptRegistry::default())),
        callbacks: callback_port,
    }
}

fn build(general: &JsonValue, wiring: Wiring) -> Fixture {
    let runtime = RecordingRuntime::default();
    let runtime_port: Arc<dyn RuntimeSink> = Arc::new(runtime.clone());
    let overlay = build_overlay(general, runtime_port);
    let callbacks = CallbackCalls::default();
    let prompts = build_prompts(callbacks.clone());
    let router = match wiring {
        Wiring::All | Wiring::WithoutDatabase => Some(Arc::new(SearchToolList::default())),
        Wiring::WithoutRouter => None,
    };
    let store = FakeStore(Arc::default(), mcp_registry(&loaded_config("{}")));
    let database = match wiring {
        Wiring::All | Wiring::WithoutRouter => {
            let port: Arc<dyn DbObjectStore> = Arc::new(store.clone());
            Some(port)
        }
        Wiring::WithoutDatabase => None,
    };
    let sync = DbObjectSync {
        overlay: Arc::new(Mutex::new(overlay)),
        environment: Arc::new(Mutex::new(BTreeMap::new())),
        agents: Arc::new(AgentRegistry::default()),
        vector_stores: Arc::new(VectorStores::default()),
        prompts,
        search_tool_router: router.clone(),
        database,
        reconcile_lock: ModelReconcileLock::default(),
    };
    Fixture {
        sync,
        store,
        runtime,
        callbacks,
        router,
    }
}

#[must_use]
pub(crate) fn general_settings(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("general settings")
}

#[must_use]
pub(crate) fn config_map(text: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(text).expect("config map")
}

#[must_use]
pub(crate) fn values_map(text: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(text).expect("values map")
}

#[must_use]
pub(crate) fn agent_response(value: JsonValue) -> AgentResponse {
    serde_json::from_value(value).expect("agent response")
}

#[must_use]
pub(crate) fn stored_tool(value: JsonValue) -> StoredSearchTool {
    serde_json::from_value(value).expect("stored search tool")
}

fn fixed_time() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("fixed timestamp")
}

pub(crate) fn row_with_params(
    prompt_id: &str,
    version: i64,
    environment: &str,
    litellm_params: PromptRowJson,
) -> PromptRow {
    PromptRow {
        id: format!("row-{prompt_id}-{version}"),
        prompt_id: prompt_id.to_owned(),
        version,
        environment: environment.to_owned(),
        created_by: Some(String::from("tester")),
        created_at: fixed_time(),
        updated_at: fixed_time(),
        litellm_params,
        prompt_info: Some(PromptRowJson::Text(format!(
            r#"{{"prompt_type":"db","environment":"{environment}"}}"#
        ))),
    }
}

#[must_use]
pub(crate) fn prompt_row(
    prompt_id: &str,
    version: i64,
    environment: &str,
    integration: &str,
) -> PromptRow {
    let params = format!(
        r#"{{"prompt_id":"{prompt_id}","prompt_integration":"{integration}","dotprompt_content":"hello"}}"#
    );
    row_with_params(prompt_id, version, environment, PromptRowJson::Text(params))
}

#[must_use]
pub(crate) fn prompt_spec(prompt_id: &str, environment: &str, prompt_type: &str) -> PromptSpec {
    PromptSpec {
        prompt_id: prompt_id.to_owned(),
        litellm_params: PromptLiteLLMParams {
            prompt_id: Some(prompt_id.to_owned()),
            prompt_integration: String::from("dotprompt"),
            api_base: None,
            api_key: None,
            provider_specific_query_params: None,
            ignore_model: false,
            ignore_optional_params: false,
            dotprompt_content: Some(String::from("hello")),
            extra: IndexMap::new(),
        },
        prompt_info: PromptInfo {
            prompt_type: prompt_type.to_owned(),
            environment: environment.to_owned(),
            extra: IndexMap::new(),
        },
        created_at: None,
        updated_at: None,
        version: Some(1_i64),
        environment: environment.to_owned(),
        created_by: None,
    }
}

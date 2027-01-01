use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use tokio::sync::OnceCell;

use super::SemanticFilterSlot;
use crate::hooks::mcp_semantic_filter::tools::tool_name;
use crate::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};

mod tests;

const NOT_STARTED: &str = "the semantic filter runtime has not started";

// the startup step and the first database reload ask for a build before the server state exists, and LiteLLM ends both before the listener opens
pub struct FilterRuntimeCell {
    state: Mutex<CellState>,
}

enum CellState {
    Waiting(Vec<WaitingBuild>),
    Ready(Arc<dyn SemanticFilterRuntime>),
    Failed(String),
}

struct WaitingBuild {
    settings: SemanticToolFilterSettings,
    index: Arc<WaitingIndex>,
}

// the index a hook holds until install runs its build
#[derive(Default)]
pub struct WaitingIndex {
    built: OnceCell<Arc<dyn SemanticToolIndex>>,
}

impl Default for FilterRuntimeCell {
    fn default() -> Self {
        Self {
            state: Mutex::new(CellState::Waiting(Vec::new())),
        }
    }
}

impl FilterRuntimeCell {
    fn ready(&self) -> Result<Arc<dyn SemanticFilterRuntime>, SemanticFilterError> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*state {
            CellState::Ready(runtime) => Ok(Arc::clone(runtime)),
            CellState::Waiting(_) => Err(SemanticFilterError::Failed(NOT_STARTED.to_owned())),
            CellState::Failed(reason) => Err(SemanticFilterError::Failed(reason.clone())),
        }
    }

    fn switch(&self, next: CellState) -> Vec<WaitingBuild> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match mem::replace(&mut *state, next) {
            CellState::Waiting(builds) => builds,
            CellState::Ready(_) | CellState::Failed(_) => Vec::new(),
        }
    }

    // every build asked so far runs in order, even one whose hook a later reload removed, since LiteLLM embeds for each
    pub async fn install(
        &self,
        runtime: Arc<dyn SemanticFilterRuntime>,
        slot: &SemanticFilterSlot,
    ) {
        let waiting = self.switch(CellState::Ready(Arc::clone(&runtime)));
        for build in waiting {
            match runtime.build_index(&build.settings).await {
                Ok(index) => {
                    let _filled = build.index.built.set(index);
                }
                Err(error) => build_failed(&build, &error, slot),
            }
        }
    }

    pub fn fail(&self, reason: String, slot: &SemanticFilterSlot) {
        let error = SemanticFilterError::Failed(reason.clone());
        for build in self.switch(CellState::Failed(reason)) {
            build_failed(&build, &error, slot);
        }
    }
}

// initialize_from_config logs the build error and returns no hook, so the startup step registers none
fn build_failed(build: &WaitingBuild, error: &SemanticFilterError, slot: &SemanticFilterSlot) {
    tracing::error!("Failed to initialize MCP semantic tool filter: {error}");
    let waiting: Arc<dyn SemanticToolIndex> = Arc::<WaitingIndex>::clone(&build.index);
    let holds_it = slot
        .current()
        .is_some_and(|hook| Arc::ptr_eq(&hook.index, &waiting));
    if holds_it && slot.remove_all() {
        tracing::warn!("Semantic tool filter hook was configured but failed to initialize");
    }
}

#[async_trait]
impl SemanticFilterRuntime for FilterRuntimeCell {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        let runtime = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match &mut *state {
                CellState::Waiting(builds) => {
                    let index = Arc::new(WaitingIndex::default());
                    builds.push(WaitingBuild {
                        settings: settings.clone(),
                        index: Arc::clone(&index),
                    });
                    return Ok(index);
                }
                CellState::Ready(runtime) => Arc::clone(runtime),
                CellState::Failed(reason) => {
                    return Err(SemanticFilterError::Failed(reason.clone()));
                }
            }
        };
        runtime.build_index(settings).await
    }

    async fn expand_mcp_tools(
        &self,
        tools: &[JsonValue],
        user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        self.ready()?
            .expand_mcp_tools(tools, user_api_key_dict)
            .await
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        match self.ready() {
            Ok(runtime) => runtime.served_mcp_names(names).await,
            Err(_not_ready) => BTreeSet::new(),
        }
    }
}

#[async_trait]
impl SemanticToolIndex for WaitingIndex {
    fn extract_user_query(&self, messages: &[JsonValue]) -> String {
        self.built
            .get()
            .map_or_else(String::new, |index| index.extract_user_query(messages))
    }

    async fn filter_tool_names(
        &self,
        query: &str,
        available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        match self.built.get() {
            Some(index) => index.filter_tool_names(query, available).await,
            None => Ok(available
                .iter()
                .map(tool_name)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()),
        }
    }

    async fn indexes_tool(&self, name: &str) -> bool {
        match self.built.get() {
            Some(index) => index.indexes_tool(name).await,
            None => false,
        }
    }

    async fn is_ready(&self) -> bool {
        match self.built.get() {
            Some(index) => index.is_ready().await,
            None => false,
        }
    }
}

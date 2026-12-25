use std::sync::Arc;

use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_core::api::messages_native_execute::seams::{PreRequestHook, SearchShortCircuit};
use betterlite_sdk::call_setup::hooks::DeploymentHook;

#[derive(Clone)]
pub struct SdkCallbackEntry {
    pub name: String,
    pub deployment: Option<Arc<dyn DeploymentHook>>,
    pub agentic: Option<Arc<dyn AgenticCallback>>,
    pub pre_request: Option<Arc<dyn PreRequestHook>>,
    pub search: Option<Arc<dyn SearchShortCircuit>>,
}

#[derive(Default)]
pub struct SdkCallbackList {
    pub(super) entries: Vec<SdkCallbackEntry>,
}

impl SdkCallbackList {
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    #[must_use]
    pub fn deployment_hooks(&self) -> Vec<Arc<dyn DeploymentHook>> {
        self.entries
            .iter()
            .filter_map(|entry| entry.deployment.as_ref().map(Arc::clone))
            .collect()
    }

    #[must_use]
    pub fn agentic_callbacks(&self) -> Vec<Arc<dyn AgenticCallback>> {
        self.entries
            .iter()
            .filter_map(|entry| entry.agentic.as_ref().map(Arc::clone))
            .collect()
    }

    #[must_use]
    pub fn pre_request_hooks(&self) -> Vec<Arc<dyn PreRequestHook>> {
        self.entries
            .iter()
            .filter_map(|entry| entry.pre_request.as_ref().map(Arc::clone))
            .collect()
    }

    #[must_use]
    pub fn search_short_circuits(&self) -> Vec<Arc<dyn SearchShortCircuit>> {
        self.entries
            .iter()
            .filter_map(|entry| entry.search.as_ref().map(Arc::clone))
            .collect()
    }
}

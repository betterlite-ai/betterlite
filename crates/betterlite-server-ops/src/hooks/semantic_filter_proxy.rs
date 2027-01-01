pub mod callback;
mod reload;
pub mod runtime;
pub mod startup;
mod tests;

use std::sync::{Arc, PoisonError, RwLock};

use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    ProxyCallback, ProxyCallbackSource,
};
use futures_util::future::{BoxFuture, ready};

use self::callback::SemanticFilterCallback;
use self::runtime::FilterRuntimeCell;
use crate::hooks::mcp_semantic_filter::{SemanticToolFilterHook, SemanticToolIndex};

// litellm.callbacks holds at most one SemanticToolFilterHook, since every one gets the same _get_custom_logger_key
#[derive(Default)]
pub struct SemanticFilterSlot {
    held: RwLock<Option<Arc<SemanticToolFilterHook>>>,
    // the lifespan hands this to the startup step and the reload, and the server installs its runtime here before the listener opens
    pub runtime: Arc<FilterRuntimeCell>,
}

impl SemanticFilterSlot {
    #[must_use]
    pub fn add(&self, hook: Arc<SemanticToolFilterHook>) -> bool {
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        if held.is_some() {
            tracing::debug!(
                "Custom logger of type SemanticToolFilterHook already exists in callbacks, not adding again"
            );
            return false;
        }
        *held = Some(hook);
        true
    }

    #[must_use]
    pub fn remove_all(&self) -> bool {
        self.held
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .is_some()
    }

    // one write lock for the check and the removal, so a hook a reload added since stays
    #[must_use]
    pub fn remove_holding(&self, index: &Arc<dyn SemanticToolIndex>) -> bool {
        self.held
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|hook| Arc::ptr_eq(&hook.index, index))
            .is_some()
    }

    #[must_use]
    pub fn current(&self) -> Option<Arc<SemanticToolFilterHook>> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn callback(&self) -> Option<Arc<dyn ProxyCallback>> {
        let hook = self.current()?;
        let callback: Arc<dyn ProxyCallback> = Arc::new(SemanticFilterCallback { hook });
        Some(callback)
    }
}

impl ProxyCallbackSource for SemanticFilterSlot {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(ready(self.callback().into_iter().collect()))
    }
}

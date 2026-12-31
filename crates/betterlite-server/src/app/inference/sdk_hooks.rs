pub(crate) mod chat;
pub(crate) mod continuation;
mod entry;
pub mod messages;
pub mod responses;
pub mod routed;
pub(crate) mod selected;
pub mod skills;
mod tests;

use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatRequest, deployment::ChatDeployment};
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::{error::CallError, state::LoggingHandle};
use opentelemetry::Context;
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_core::api::messages_native_execute::seams::{PreRequestHook, SearchShortCircuit};
use betterlite_sdk::call_setup::hooks::DeploymentHook;

use self::skills::SkillsDeployment;
use crate::proxy_logging::state::ProxyLogging;
use crate::state::sdk_callbacks::Slot;
use crate::state::sdk_callbacks::error::SdkCallbackError;

// One read of litellm.callbacks for a call, so a reload never changes the hooks under a running attempt
#[derive(Clone, Default)]
pub struct SdkHooks {
    pub configured_chat: bool,
    // the list's deployment views, then the skills hook, which PROXY_HOOKS adds after the configured callbacks
    pub deployment: Vec<Arc<dyn DeploymentHook>>,
    pub pre_request: Vec<Arc<dyn PreRequestHook>>,
    pub search: Vec<Arc<dyn SearchShortCircuit>>,
    pub agentic: Vec<Arc<dyn AgenticCallback>>,
}

impl SdkHooks {
    pub fn snapshot(callbacks: &Slot, logging: &ProxyLogging) -> Result<Self, SdkCallbackError> {
        if let Some(slot) = Context::current().get::<Mutex<Option<Self>>>()
            && let Some(hooks) = slot.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            return Ok(hooks);
        }
        let list = callbacks.snapshot()?;
        let mut deployment = list.deployment_hooks();
        let agentic = list.agentic_callbacks();
        let configured_chat = !deployment.is_empty() || !agentic.is_empty();
        if let Some(hook) = logging.skills_hook() {
            deployment.push(Arc::new(SkillsDeployment { hook }));
        }
        Ok(Self {
            deployment,
            pre_request: list.pre_request_hooks(),
            search: list.search_short_circuits(),
            configured_chat,
            agentic,
        })
    }
}

use std::sync::{Arc, Weak};

use betterlite_guardrails::guardrail_base::GuardrailBase;

use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};
use crate::guardrails::hook_execution::execute::GuardrailBases;
use crate::guardrails::pipeline_executor::hooks::{PipelineGuardrail, PipelineGuardrailLookup};
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks, StreamingSupport};
use crate::proxy_logging::state::{ProxyLogging, listed_callbacks};

// The ports live inside ProxyLogging's hooks service, so a strong handle would keep it alive forever
pub struct LiveGuardrails {
    pub logging: Weak<ProxyLogging>,
}

// LiteLLM's PipelineExecutor.find_guardrail_callback: the first listed CustomGuardrail with that name
fn named_guardrail(
    logging: &Weak<ProxyLogging>,
    guardrail_name: &str,
) -> Option<Arc<dyn ProxyCallback>> {
    let held = logging.upgrade()?;
    let listed = listed_callbacks(&held);
    listed
        .iter()
        .find(|callback| {
            callback
                .guardrail()
                .and_then(GuardrailCallback::guardrail_name)
                == Some(guardrail_name)
        })
        .map(Arc::clone)
}

// The held class answers the step's facts and takes the step's log target itself
impl PipelineGuardrailLookup for LiveGuardrails {
    fn find(&self, guardrail_name: &str) -> Option<Arc<dyn PipelineGuardrail>> {
        let callback = named_guardrail(&self.logging, guardrail_name)?;
        let held = callback.guardrail()?.as_live()?;
        Some(Arc::new(held.clone()))
    }
}

impl GuardrailBases for LiveGuardrails {
    fn base(&self, callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        callback.guardrail()?.base()
    }
}

// LiteLLM's supports_unified_execution and supports_streaming_execution for the listed guardrail
impl PipelineCallbacks for LiveGuardrails {
    fn find_guardrail_callback(&self, guardrail_name: &str) -> Option<StreamingSupport> {
        let callback = named_guardrail(&self.logging, guardrail_name)?;
        let HookOverrides {
            apply_guardrail,
            post_call,
            streaming,
            ..
        } = callback.overrides();
        let unified_execution = apply_guardrail && !callback.use_native_lifecycle_hooks();
        let assembled_post_call = post_call.success && !streaming.iterator;
        Some(StreamingSupport {
            unified_execution,
            streaming_execution: unified_execution || assembled_post_call,
        })
    }
}

use std::sync::{Arc, Weak};

use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;

use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};
use crate::guardrails::hook_execution::execute::GuardrailBases;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, PipelineGuardrail, PipelineGuardrailLookup,
};
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks, StreamingSupport};
use crate::proxy_logging::state::{ProxyLogging, listed_callbacks};

// The ports live inside ProxyLogging's hooks service, so a strong handle would keep it alive forever
pub struct LiveGuardrails {
    pub logging: Weak<ProxyLogging>,
}

// One listed guardrail callback as the pipeline steps take it, with the base its guardrail carries
pub struct ListedGuardrail {
    callback: Arc<dyn ProxyCallback>,
    base: Arc<GuardrailBase>,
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

fn surface_of(callback: &dyn ProxyCallback) -> HookSurface {
    let HookOverrides {
        apply_guardrail,
        post_call,
        streaming,
        ..
    } = callback.overrides();
    let apply = ApplySurface {
        own_apply_guardrail: apply_guardrail,
        use_native_lifecycle_hooks: callback.use_native_lifecycle_hooks(),
    };
    let post_call_hooks = PostCallSurface {
        own_success_hook: post_call.success,
        own_streaming_iterator_hook: streaming.iterator,
    };
    HookSurface {
        apply,
        post_call: post_call_hooks,
    }
}

impl PipelineGuardrailLookup for LiveGuardrails {
    fn find(&self, guardrail_name: &str) -> Option<Arc<dyn PipelineGuardrail>> {
        let callback = named_guardrail(&self.logging, guardrail_name)?;
        let base = callback.guardrail()?.base()?;
        Some(Arc::new(ListedGuardrail { callback, base }))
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
        let surface = surface_of(callback.as_ref());
        let unified_execution =
            surface.apply.own_apply_guardrail && !surface.apply.use_native_lifecycle_hooks;
        let assembled_post_call =
            surface.post_call.own_success_hook && !surface.post_call.own_streaming_iterator_hook;
        Some(StreamingSupport {
            unified_execution,
            streaming_execution: unified_execution || assembled_post_call,
        })
    }
}

impl PipelineGuardrail for ListedGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        self.callback
            .guardrail()
            .and_then(GuardrailCallback::guardrail_name)
    }

    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }

    fn hook_surface(&self) -> HookSurface {
        surface_of(self.callback.as_ref())
    }

    fn records_own_information(&self) -> bool {
        self.base.settings.switches.records_own_information
    }

    fn messages_cover_full_request(&self) -> bool {
        self.callback
            .guardrail()
            .is_some_and(GuardrailCallback::covers_full_request)
    }

    fn scan_raw_request(&self) -> bool {
        self.callback
            .guardrail()
            .is_some_and(GuardrailCallback::scan_raw_request)
    }

    fn skip_flags(&self) -> GuardrailSkipFlags {
        self.callback
            .guardrail()
            .map_or_else(GuardrailSkipFlags::default, GuardrailCallback::skip_flags)
    }

    fn live_callback(&self) -> Option<&LiveCallback> {
        self.callback
            .guardrail()
            .and_then(GuardrailCallback::as_live)
    }

    // a held class takes the step's log target; ProxyCallback's apply_guardrail has no slot for one
    fn apply_guardrail<'guardrail>(
        &'guardrail self,
        inputs: GuardrailApiInputs,
        request_data: &'guardrail mut Object,
        input_type: GuardrailInputType,
        logging_obj: Option<&'guardrail mut GuardrailLogTarget>,
    ) -> HookFuture<'guardrail, Result<GuardrailApiInputs, GuardrailFailure>> {
        match self.live_callback() {
            Some(held) => PipelineGuardrail::apply_guardrail(
                held,
                inputs,
                request_data,
                input_type,
                logging_obj,
            ),
            None => self
                .callback
                .apply_guardrail(inputs, request_data, input_type),
        }
    }
}

use std::future::Future;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    HookSurface, NamedGuardrail, PostCallHook,
};

use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;

// LiteLLM's CustomLogger surface the pipeline step dispatches on
pub trait StepCallback: GuardrailContract + NamedGuardrail + Send + Sync {
    fn hook_surface(&self) -> HookSurface;

    fn records_own_information(&self) -> bool;

    // a hook that changes the response in place does so through call.response and returns None
    fn async_post_call_success_hook(
        &self,
        call: PostCallHook<'_>,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send;

    fn supports_unified_execution(&self) -> bool {
        let surface = self.hook_surface().apply;
        surface.own_apply_guardrail && !surface.use_native_lifecycle_hooks
    }

    fn supports_streaming_execution(&self) -> bool {
        let surface = self.hook_surface().post_call;
        self.supports_unified_execution()
            || (surface.own_success_hook && !surface.own_streaming_iterator_hook)
    }
}

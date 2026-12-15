use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::capability::find_guardrail_callback;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    CallbackEntry, HookSurface, NamedGuardrail, PostCallHook, UserApiKey,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::streaming_rewrite::callback::StepCallback;

use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::ChunkAssembler;
use crate::guardrails::unified_chat::stamps::StampSource;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall, UnifiedGuardrailHooks,
};
use crate::guardrails::unified_guardrail::recorder::AppliedGuardrailRecorder;

// The boxed future every port answers with, so the traits stay object safe beside B10182's RPITIT ones
pub type HookFuture<'future, T> = Pin<Box<dyn Future<Output = T> + Send + 'future>>;

// One held guardrail as the pipeline sees it: B8666's live class behind the ports B3246, B3680 and B10182 take
pub trait PipelineGuardrail: Send + Sync {
    fn guardrail_name(&self) -> Option<&str>;

    fn guardrail_base(&self) -> &Arc<GuardrailBase>;

    fn hook_surface(&self) -> HookSurface;

    fn records_own_information(&self) -> bool;

    fn messages_cover_full_request(&self) -> bool;

    fn scan_raw_request(&self) -> bool;

    fn skip_flags(&self) -> GuardrailSkipFlags {
        GuardrailSkipFlags::default()
    }

    fn live_callback(&self) -> Option<&LiveCallback> {
        None
    }

    fn apply_guardrail<'guardrail>(
        &'guardrail self,
        inputs: GuardrailApiInputs,
        request_data: &'guardrail mut BTreeMap<String, GuardrailValue>,
        input_type: GuardrailInputType,
        logging_obj: Option<&'guardrail mut GuardrailLogTarget>,
    ) -> HookFuture<'guardrail, Result<GuardrailApiInputs, GuardrailFailure>>;
}

// B3246's lookup behind a handle the executor can hold; find_guardrail_callback still does the lookup
pub trait PipelineGuardrailLookup: Send + Sync {
    fn find(&self, guardrail_name: &str) -> Option<Arc<dyn PipelineGuardrail>>;
}

#[derive(Clone)]
pub struct RegisteredEntry(pub Arc<dyn PipelineGuardrail>);

impl NamedGuardrail for RegisteredEntry {
    fn guardrail_name(&self) -> Option<&str> {
        self.0.guardrail_name()
    }
}

impl CallbackEntry for RegisteredEntry {
    type Guardrail = Self;

    fn as_guardrail(&self) -> Option<&Self> {
        Some(self)
    }
}

// A lookup over the guardrails a caller already holds, for callers that have them as values
pub struct RegisteredGuardrails(pub Vec<RegisteredEntry>);

impl PipelineGuardrailLookup for RegisteredGuardrails {
    fn find(&self, guardrail_name: &str) -> Option<Arc<dyn PipelineGuardrail>> {
        find_guardrail_callback(guardrail_name, &self.0).map(|entry| Arc::clone(&entry.0))
    }
}

// LiteLLM's async_pre_call_hook for a guardrail that runs its own hook: None, a dict, a str or a returned exception
pub struct OwnPreCall<'call> {
    pub guardrail_name: &'call str,
    pub callback: Option<&'call dyn PipelineGuardrail>,
    pub data: &'call mut BTreeMap<String, GuardrailValue>,
    pub user_api_key_dict: &'call UserApiKey,
    pub call_type: &'call str,
}

// LiteLLM's async_post_call_success_hook for a guardrail that runs its own hook
pub struct OwnPostCall<'call> {
    pub guardrail_name: &'call str,
    pub callback: Option<&'call dyn PipelineGuardrail>,
    pub data: &'call mut BTreeMap<String, GuardrailValue>,
    pub user_api_key_dict: &'call UserApiKey,
    pub response: &'call mut Option<GuardrailValue>,
}

// B8666 implements this over the held classes and forwards to their own hook methods
pub trait OwnGuardrailHooks: Send + Sync {
    fn pre_call<'hook>(
        &'hook self,
        call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>>;

    fn post_call_success<'hook>(
        &'hook self,
        call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>>;
}

// B3680's hooks behind the executor's handle; the future lives as long as the step's data borrow
pub trait PipelineUnifiedHooks: Send + Sync {
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call;

    fn run_post_call_success<'scope, 'call>(
        &'scope self,
        guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        request: HookRequest<'call>,
        response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call;
}

impl<S, A, H, R> PipelineUnifiedHooks for UnifiedGuardrailHooks<S, A, H, R>
where
    S: StampSource + Send + Sync + 'static,
    A: ChunkAssembler + Send + Sync + 'static,
    H: PostCallSuccessHook + Send + Sync + 'static,
    R: AppliedGuardrailRecorder + Send + Sync + 'static,
{
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(Self::pre_call(self, call))
    }

    fn run_post_call_success<'scope, 'call>(
        &'scope self,
        guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        request: HookRequest<'call>,
        response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(Self::post_call_success(self, guardrail, request, response))
    }
}

// One step's guardrail as B10182's step and the legacy stream adapter take it
#[derive(Clone, Copy)]
pub struct StepGuardrail<'guardrail> {
    pub handle: &'guardrail dyn PipelineGuardrail,
    pub own_hooks: &'guardrail dyn OwnGuardrailHooks,
    pub name: &'guardrail str,
}

impl NamedGuardrail for StepGuardrail<'_> {
    fn guardrail_name(&self) -> Option<&str> {
        Some(self.name)
    }
}

impl GuardrailContract for StepGuardrail<'_> {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        self.handle
            .apply_guardrail(inputs, request_data, input_type, logging_obj)
            .await
    }

    fn messages_cover_full_request(&self) -> bool {
        self.handle.messages_cover_full_request()
    }
}

impl StepCallback for StepGuardrail<'_> {
    fn hook_surface(&self) -> HookSurface {
        self.handle.hook_surface()
    }

    fn records_own_information(&self) -> bool {
        self.handle.records_own_information()
    }

    fn async_post_call_success_hook(
        &self,
        call: PostCallHook<'_>,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        let callback = *self;
        async move {
            callback
                .own_hooks
                .post_call_success(OwnPostCall {
                    guardrail_name: callback.name,
                    callback: Some(callback.handle),
                    data: call.data,
                    user_api_key_dict: call.user_api_key_dict,
                    response: call.response,
                })
                .await
        }
    }
}

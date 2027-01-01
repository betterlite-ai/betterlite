pub(super) mod attempt;
pub mod error;
mod kwargs;
mod reasoning;
mod tests;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::api::chat_agentic_loop::{ChatContinuation, ChatLoopCall, ChatLoopResult};
use betterlite_core::api::provider_chat_hooks::ProviderChatCall;
use betterlite_core::api::provider_chat_hooks::openai::run_openai_chat_hooks;
use betterlite_sdk::call_wrapper::error::CallError;

use self::attempt::ProviderAttempt;
use self::error::ProviderStepError;
use super::sdk_hooks::chat::GatewayContinuation;

const STARTUP_INDEX: &str = "_betterlite_startup_index";

pub(crate) struct ModelAliases(pub(crate) BTreeMap<String, String>);

pub(super) async fn run_provider_hooks<Continuation>(
    chat: &ChatLoopCall<'_>,
    attempt: &ProviderAttempt,
    callbacks: &[Arc<dyn AgenticCallback>],
    continuation: &Continuation,
) -> Result<Option<ChatLoopResult>, ProviderStepError>
where
    Continuation: ChatContinuation + ?Sized,
{
    // A mock completion bypasses the provider and therefore has no prepared request.
    let Some(inputs) = attempt.take_inputs()? else {
        return Ok(None);
    };
    let provider_call = ChatLoopCall {
        messages: &inputs.messages,
        optional_params: &inputs.params,
        kwargs: &attempt.kwargs,
        ..*chat
    };
    let hooked = ProviderChatCall {
        chat: &provider_call,
        callbacks,
    };
    Ok(run_openai_chat_hooks(&hooked, continuation).await?)
}

pub(super) struct ProviderFollowup<'call> {
    pub(super) gateway: &'call GatewayContinuation,
    pub(super) request: &'call JsonMap,
}

#[async_trait]
impl ChatContinuation for ProviderFollowup<'_> {
    type Error = CallError;

    async fn complete(
        &self,
        model: &str,
        messages: &[FollowupMessage],
        params: &JsonMap,
        kwargs: &JsonMap,
    ) -> Result<ChatLoopResult, CallError> {
        let gateway = self.gateway;
        // The router's TLS selection stays local to the continuation, outside callback kwargs.
        let mut forwarded = Cow::Borrowed(kwargs);
        if let Some(index) = self.request.get(STARTUP_INDEX) {
            forwarded
                .to_mut()
                .insert(STARTUP_INDEX.to_owned(), index.clone());
        }
        if gateway
            .deployment
            .drop_policy
            .additional_drop_params
            .is_empty()
        {
            return gateway.complete(model, messages, params, &forwarded).await;
        }
        // A provider rerun calls acompletion directly. The transport must not fall back to the router's drop list.
        let mut deployment = gateway.deployment.clone();
        deployment.drop_policy.additional_drop_params.clear();
        let followup = GatewayContinuation {
            deployment,
            target: gateway.target.clone(),
            hooks: gateway.hooks.clone(),
            logging: gateway.logging.clone(),
            clock: gateway.clock.clone(),
        };
        followup.complete(model, messages, params, &forwarded).await
    }
}

use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::prompt_security_conversation::initialize::PromptSecurityArgs;
use betterlite_guardrails::prompt_security_conversation::{Options, PromptSecurity, Slots};

use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::vendor_hook::contract_hook::ContractHook;
use crate::guardrail_message_scope::text_slot::{message_slot_texts, message_with_slot_texts};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

pub(super) fn build(
    ports: &ClassPorts,
    args: &PromptSecurityArgs,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guard = PromptSecurity::new(
        args,
        Options::default(),
        ports.environment.as_ref(),
        ports.client.client.clone(),
        Slots {
            read: message_slot_texts,
            replace: message_with_slot_texts,
        },
    )?;
    Ok(LiveGuardrail::Vendor(Box::new(ContractHook {
        guard,
        class_name: "PromptSecurityGuardrail",
        overrides: HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        },
    })))
}

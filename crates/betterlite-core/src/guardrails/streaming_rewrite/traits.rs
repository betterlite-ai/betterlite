use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use super::shapes::RequestData;

pub type UserApiKey = BTreeMap<String, GuardrailValue>;

pub trait NamedGuardrail {
    fn guardrail_name(&self) -> Option<&str>;
}

// LiteLLM reads these from type(callback).__dict__ and from comparisons with CustomLogger's methods
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookSurface {
    pub apply: ApplySurface,
    pub post_call: PostCallSurface,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplySurface {
    pub own_apply_guardrail: bool,
    pub use_native_lifecycle_hooks: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostCallSurface {
    pub own_success_hook: bool,
    pub own_streaming_iterator_hook: bool,
}

pub struct PostCallHook<'hook> {
    pub data: &'hook mut RequestData,
    pub user_api_key_dict: &'hook UserApiKey,
    pub response: &'hook mut Option<GuardrailValue>,
}

// One litellm.callbacks entry; only CustomGuardrail instances are guardrails
pub trait CallbackEntry {
    type Guardrail: NamedGuardrail;

    fn as_guardrail(&self) -> Option<&Self::Guardrail>;
}

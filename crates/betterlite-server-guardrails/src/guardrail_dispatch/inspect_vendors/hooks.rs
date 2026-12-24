use crate::guardrail_dispatch::apply_vendors::APPLY_ONLY;
pub(super) use crate::guardrails::callback_caps::traits::HookOverrides;
pub(super) const APPLY: u8 = 1_u8;
pub(super) const PRE: u8 = 2_u8;
pub(super) const MOD: u8 = 4_u8;
pub(super) const POST: u8 = 8_u8;
pub(super) const STREAM: u8 = 16_u8;
pub(super) const fn overrides(flags: u8) -> HookOverrides {
    let mut overrides = APPLY_ONLY;
    overrides.apply_guardrail = flags & APPLY != 0;
    overrides.request.pre_call = flags & PRE != 0;
    overrides.request.moderation = flags & MOD != 0;
    overrides.post_call.success = flags & POST != 0;
    overrides.streaming.iterator = flags & STREAM != 0;
    overrides
}
macro_rules! hook_identity {
    ($class:expr, $flags:expr) => {
        fn class_name(&self) -> &'static str {
            $class
        }
        fn overrides(&self) -> super::hooks::HookOverrides {
            super::hooks::overrides($flags)
        }
    };
}
macro_rules! hook_pre_call {
    ($this:ident, $key:ident, $data:ident, $call_type:ident, $body:block) => {
        fn pre_call<'call>(
            &'call self,
            $key: &'call UserAPIKeyAuth,
            $data: &'call mut Object,
            $call_type: &'call str,
        ) -> HookFuture<'call, PreCallOutcome> {
            let $this = self;
            Box::pin(async move { ($body).map(|()| PreCallOutcome::Data($data.clone())) })
        }
    };
}
macro_rules! hook_post_success {
    ($this:ident, $key:ident, $data:ident, $response:ident, $body:block) => {
        fn post_call_success<'call>(
            &'call self,
            $key: Option<&'call UserAPIKeyAuth>,
            $data: &'call mut Object,
            $response: &'call mut GuardrailValue,
        ) -> HookFuture<'call, Option<GuardrailValue>> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_streaming_iterator {
    ($this:ident, $stream:ident, $body:block) => {
        fn streaming_iterator<'call>(
            &'call self,
            $stream: VendorStream<'call>,
        ) -> HookFuture<'call, Option<VendorStream<'call>>> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_apply_guardrail {
    ($this:ident, $inputs:ident, $data:ident, $input_type:ident, $log:ident, $body:block) => {
        fn apply_guardrail<'call>(
            &'call self,
            $inputs: GuardrailApiInputs,
            $data: &'call mut Object,
            $input_type: GuardrailInputType,
            $log: Option<&'call mut GuardrailLogTarget>,
        ) -> HookFuture<'call, GuardrailApiInputs> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
pub(super) use {
    hook_apply_guardrail, hook_identity, hook_post_success, hook_pre_call, hook_streaming_iterator,
};

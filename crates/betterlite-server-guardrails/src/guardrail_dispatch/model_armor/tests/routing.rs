use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use rstest::rstest;

use super::CLEAN;
use super::support::armor;
use crate::guardrail_dispatch::tests::caller;
use crate::guardrails::hook_execution::execute::{CallContext, GuardrailHook, HookPath, hook_path};

#[rstest]
#[case::pre_call(GuardrailHook::PreCall)]
#[case::during_call(GuardrailHook::DuringCall)]
#[case::post_call(GuardrailHook::PostCall(JsonValue::Null))]
#[tokio::test]
async fn armor_callback_keeps_the_native_lifecycle_hooks_on_its_own_path(
    #[case] hook: GuardrailHook,
) {
    let guard = armor(vec![(200, CLEAN)]).await;
    let callbacks = guard.callbacks.callbacks().await;
    assert_eq!(callbacks.len(), 1);
    let callback = callbacks[0].as_ref();
    assert!(callback.overrides().apply_guardrail);
    assert!(callback.use_native_lifecycle_hooks());
    let user = caller();
    let scope = CallContext {
        user_api_key_dict: Some(&user),
        call_type: HookCallType::Known(CallType::Acompletion),
    };
    assert_eq!(hook_path(callback, &hook, scope), HookPath::Own);
}

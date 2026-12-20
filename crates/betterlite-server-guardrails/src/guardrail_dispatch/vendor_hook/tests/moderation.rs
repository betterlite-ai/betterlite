use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::{HookFuture, VendorHook};
use super::{Calls, caller_id, identified_caller, recorded, vendor_callback};
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{HookOverrides, ProxyCallback as _};

struct Moderator {
    calls: Calls,
}

impl VendorHook for Moderator {
    fn class_name(&self) -> &'static str {
        "ModeratingGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.moderation = true;
        hooks
    }

    fn moderation<'call>(
        &'call self,
        key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(("moderation", key.and_then(caller_id)));
        data.insert("masked".to_owned(), GuardrailValue::Boolean(true));
        data.insert(
            "call_type".to_owned(),
            GuardrailValue::Text(call_type.to_owned()),
        );
        Box::pin(async {
            Err(GuardrailFailure::Http {
                status: 400,
                detail: "blocked".to_owned(),
            })
        })
    }
}

fn moderator() -> (Calls, Box<dyn VendorHook>) {
    let calls = Calls::default();
    let hook = Moderator {
        calls: Arc::clone(&calls),
    };
    (calls, Box::new(hook))
}

#[tokio::test]
async fn seam_live_moderation_forwards_the_caller() {
    let (calls, hook) = moderator();
    let live = LiveGuardrail::Vendor(hook);
    let mut data = BTreeMap::new();
    let key = identified_caller();
    let failure = live
        .moderation(Some(&key), &mut data, "acompletion")
        .await
        .unwrap_err();
    assert_eq!(failure.to_string(), "blocked");
    assert_eq!(data.get("masked"), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        recorded(&calls),
        vec![("moderation", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_callback_moderation_writes_back_and_maps_the_failure() {
    let (calls, hook) = moderator();
    let callback = vendor_callback(hook);
    let mut data = JsonMap::new();
    let key = identified_caller();
    let error = callback
        .moderation(
            &mut data,
            Some(&key),
            HookCallType::Known(CallType::Acompletion),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 400,
            detail: "blocked".to_owned(),
        }
    );
    assert_eq!(data.get("masked"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        recorded(&calls),
        vec![("moderation", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn unmapped_callback_moderation_hands_the_live_guardrail_the_route_type_name() {
    let (calls, hook) = moderator();
    let callback = vendor_callback(hook);
    let mut data = JsonMap::new();
    let key = identified_caller();
    let error = callback
        .moderation(
            &mut data,
            Some(&key),
            HookCallType::Unlisted("aget_responses"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 400,
            detail: "blocked".to_owned(),
        }
    );
    assert_eq!(
        data.get("call_type"),
        Some(&JsonValue::String("aget_responses".to_owned()))
    );
    assert_eq!(
        recorded(&calls),
        vec![("moderation", Some("caller-7".to_owned()))]
    );
}

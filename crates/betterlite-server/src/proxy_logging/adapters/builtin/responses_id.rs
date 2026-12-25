use async_trait::async_trait;

use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};

const CALLBACK_NAME: &str = "ResponsesIDSecurity";

pub(super) struct ResponsesIDSecurity;

#[async_trait]
impl ProxyCallback for ResponsesIDSecurity {
    // HookOverrides::default() is this same all-false value, so a body mutant returns the same struct
    #[cfg_attr(test, mutants::skip)]
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        CALLBACK_NAME
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}

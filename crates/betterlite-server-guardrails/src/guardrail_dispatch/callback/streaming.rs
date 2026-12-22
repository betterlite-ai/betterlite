use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::vendor_hook::VendorHook as _;

mod tests;

// each held class answers only the streaming_* attributes its LiteLLM class sets
pub(super) fn streaming_attributes(live: &LiveGuardrail) -> BTreeMap<String, GuardrailValue> {
    match live {
        LiveGuardrail::Vendor(hook) => hook.streaming_attributes(),
        LiveGuardrail::ToolPermission(_)
        | LiveGuardrail::ToolPolicy(_)
        | LiveGuardrail::Compression
        | LiveGuardrail::Presidio(_)
        | LiveGuardrail::SemanticGuard(_)
        | LiveGuardrail::VigilGuard(_)
        | LiveGuardrail::Typesafe(_)
        | LiveGuardrail::Xecguard(_) => BTreeMap::new(),
    }
}

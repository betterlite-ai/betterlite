use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::RouteCatalog;

use crate::guardrails::callback_caps::caps::IteratorKind;

use super::env::{FactFlag, GuardrailFacts};

// The class attributes _callback_capabilities reads before it appends an iterator override
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallbackFacts {
    pub defines_iterator_hook: bool,
    pub defines_apply_guardrail: bool,
    pub use_native_lifecycle_hooks: FactFlag,
}

// LiteLLM's if/elif on the leaf class __dict__; a type that defines both hooks is Override
#[must_use]
pub const fn classify_iterator_kind(facts: CallbackFacts) -> Option<IteratorKind> {
    if facts.defines_iterator_hook {
        return Some(IteratorKind::Override);
    }
    if facts.defines_apply_guardrail && !facts.use_native_lifecycle_hooks.0 {
        return Some(IteratorKind::ApplyGuardrail);
    }
    None
}

// LiteLLM's effective_kind expression; a plain logger has no facts and keeps its kind
#[must_use]
pub fn effective_kind(
    kind: IteratorKind,
    stream_needs_translation: bool,
    facts: Option<GuardrailFacts>,
) -> IteratorKind {
    let Some(guardrail_facts) = facts else {
        return kind;
    };
    let translates = kind == IteratorKind::Override
        && stream_needs_translation
        && guardrail_facts.uses_apply_guardrail_interface
        && !guardrail_facts.use_native_lifecycle_hooks
        && !guardrail_facts.mask_response_content.0;
    if translates {
        IteratorKind::ApplyGuardrail
    } else {
        kind
    }
}

// _stream_requires_guardrail_translation: only the Anthropic messages route takes the non-OpenAI stream
#[must_use]
pub fn stream_requires_translation(routes: &RouteCatalog, request_route: Option<&str>) -> bool {
    let Some(route) = request_route.filter(|route| !route.is_empty()) else {
        return false;
    };
    let Ok(Some(call_types)) = routes.call_types_for(route) else {
        return false;
    };
    call_types.first() == Some(&CallType::AnthropicMessages)
}

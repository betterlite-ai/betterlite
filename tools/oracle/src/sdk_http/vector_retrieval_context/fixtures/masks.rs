use std::future::ready;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
};
use indexmap::IndexMap;

use super::{Mode, Script, Trace};

pub(super) struct Mask {
    pub(super) base: Arc<GuardrailBase>,
    pub(super) mode: Mode,
    pub(super) trace: Trace,
}

impl PipelineGuardrail for Mask {
    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }
    fn guardrail_name(&self) -> Option<&str> {
        self.base.settings.guardrail_name.as_deref()
    }
    fn records_own_information(&self) -> bool {
        false
    }
    fn messages_cover_full_request(&self) -> bool {
        true
    }
    fn scan_raw_request(&self) -> bool {
        false
    }
    fn hook_surface(&self) -> HookSurface {
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: self.base.settings.switches.uses_apply_guardrail_interface,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: false,
                own_streaming_iterator_hook: false,
            },
        }
    }

    fn apply_guardrail<'guardrail>(
        &'guardrail self,
        mut inputs: GuardrailApiInputs,
        _request_data: &'guardrail mut Object,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&'guardrail mut GuardrailLogTarget>,
    ) -> HookFuture<'guardrail, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(async move {
            let name = self.guardrail_name().unwrap_or_default();
            let text = inputs
                .texts
                .as_mut()
                .and_then(|texts| texts.first_mut())
                .ok_or_else(|| GuardrailFailure::Other("missing context text".to_owned()))?;
            self.trace
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((name.to_owned(), text.clone()));
            if name == "mask_a" {
                text.push_str("masked");
                return Ok(inputs);
            }
            if self.mode == Mode::Block {
                return Err(blocked());
            }
            let Some(messages) = inputs.structured_messages.as_mut() else {
                return Ok(inputs);
            };
            if text.contains("\n\nb\n") {
                messages.clear();
            } else {
                messages.extend_from_within(..);
            }
            Ok(inputs)
        })
    }
}

fn blocked() -> GuardrailFailure {
    let mut detail = IndexMap::new();
    for (field, value) in [
        ("class", "BadRequestError"),
        ("type", "guardrail_intervention"),
        ("code", "guardrail_blocked"),
        ("message", "litellm.BadRequestError: blocked"),
    ] {
        detail.insert(field.to_owned(), GuardrailValue::Text(value.to_owned()));
    }
    detail.insert("param".to_owned(), GuardrailValue::Null);
    GuardrailFailure::HttpObject {
        status: 400,
        detail,
    }
}

impl OwnGuardrailHooks for Script {
    fn pre_call<'hook>(
        &'hook self,
        call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(async move {
            if call.data.contains_key("litellm_metadata") || !call.data.contains_key("metadata") {
                return Err(GuardrailFailure::Other(
                    "unexpected own hook metadata".to_owned(),
                ));
            }
            let Some(GuardrailValue::Array(messages)) = call.data.get("messages") else {
                return Err(GuardrailFailure::Other(
                    "missing retrieved messages".to_owned(),
                ));
            };
            let [GuardrailValue::Object(message)] = messages.as_slice() else {
                return Err(GuardrailFailure::Other("expected one context".to_owned()));
            };
            let Some(GuardrailValue::Text(text)) = message.get("content") else {
                return Err(GuardrailFailure::Other("missing retrieved text".to_owned()));
            };
            self.trace
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((call.guardrail_name.to_owned(), text.clone()));
            Err(blocked())
        })
    }

    fn post_call_success<'hook>(
        &'hook self,
        _call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(ready(Ok(None)))
    }
}

mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::custom_code::config::CustomCodeGuardrailParams;
use betterlite_guardrails::custom_code::error::CustomCodeApplyError;
use betterlite_guardrails::custom_code::inputs::CustomCodeInputs;
use betterlite_guardrails::custom_code::{CustomCodeGuardrail, initialize_guardrail};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::code_kind_error::CodeKindError;
use betterlite_logging::rubrik_delivery::clock::Clock as _;
use betterlite_logging::rubrik_delivery::clock::SystemClock;
use indexmap::IndexMap;

use super::apply_vendors::APPLY_ONLY;
use super::collected::Collected;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::scan_vendors::convert;
use super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;

struct CodeHook {
    guard: Arc<CustomCodeGuardrail>,
    base: GuardrailBase,
}

// LiteLLM's initializer reads the guardrail's own name, custom_code and timeout; mode and default_on live in the base
pub(super) fn build(
    ports: &ClassPorts,
    params: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let fields = &params.base.fields;
    let settings = CustomCodeGuardrailParams {
        custom_code: fields.custom_code.clone(),
        guardrail_name: base.settings.guardrail_name.clone(),
        timeout: fields.timeout,
    };
    let mut collected = Collected::<CustomCodeGuardrail>(None);
    let guard = initialize_guardrail(
        settings,
        Arc::clone(&ports.custom_code.module),
        unix_now,
        &mut collected,
    )
    .map_err(CodeKindError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(CodeHook {
        guard,
        base: base.clone(),
    })))
}

// ast-grep-ignore: no-one-line-functions - the guardrail initializer takes a fn pointer and the hook and its tests share the logging wall clock
fn unix_now() -> Duration {
    SystemClock.now_unix()
}

impl VendorHook for CodeHook {
    fn class_name(&self) -> &'static str {
        "CustomCodeGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        APPLY_ONLY
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let code_inputs = split_inputs(&inputs)?;
            match self
                .guard
                .apply_guardrail(code_inputs, data, input_type)
                .await
            {
                Ok(returned) => convert(&returned.to_value()),
                Err(error) => Err(code_failure(&self.base, data, error)),
            }
        })
    }
}

// The code sees every GenericGuardrailAPIInputs key, and a modify replaces only texts, images and tool_calls
fn split_inputs(inputs: &GuardrailApiInputs) -> Result<CustomCodeInputs, GuardrailFailure> {
    let mut extra: BTreeMap<String, GuardrailValue> = convert(inputs)?;
    let texts = extra
        .remove("texts")
        .map(|value| convert(&value))
        .transpose()?;
    let images = extra
        .remove("images")
        .map(|value| convert(&value))
        .transpose()?;
    let tool_calls = extra
        .remove("tool_calls")
        .map(|value| convert(&value))
        .transpose()?;
    Ok(CustomCodeInputs {
        texts,
        images,
        tool_calls,
        extra,
    })
}

fn code_failure(
    base: &GuardrailBase,
    data: &Object,
    error: CustomCodeApplyError,
) -> GuardrailFailure {
    match error {
        CustomCodeApplyError::Blocked {
            reason,
            guardrail,
            detection_info,
        } => GuardrailFailure::HttpObject {
            status: 400_u16,
            detail: IndexMap::from([
                ("error".to_owned(), GuardrailValue::Text(reason)),
                ("guardrail".to_owned(), GuardrailValue::Text(guardrail)),
                (
                    "detection_info".to_owned(),
                    GuardrailValue::Object(detection_info),
                ),
            ]),
        },
        CustomCodeApplyError::Passthrough {
            message,
            detection_info,
        } => base.passthrough_failure(&message, data, Some(detection_info), None),
        CustomCodeApplyError::Execution(source) => GuardrailFailure::Other(source.to_string()),
    }
}

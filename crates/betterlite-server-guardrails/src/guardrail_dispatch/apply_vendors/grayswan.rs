use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::grayswan::GraySwanGuardrail;
use betterlite_guardrails::grayswan::error::{
    GRAYSWAN_BLOCK_ERROR_MSG, GraySwanFailure, GraySwanGuardrailAPIError,
};
use betterlite_guardrails::grayswan::grayswan_monitoring::RequestContext;
use betterlite_guardrails::grayswan::wire::{
    GraySwanDynamicParams, GraySwanInput, GraySwanVerdict,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::third_party_init_a::grayswan::GraySwanArgs;
use indexmap::IndexMap;
use std::sync::Arc;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

pub(super) fn build(
    ports: &ClassPorts,
    args: &GraySwanArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let guard = GraySwanGuardrail::new(
        args.clone(),
        base.clone(),
        ports.client.client.clone(),
        &environment,
    )?;
    Ok(LiveGuardrail::Vendor(Box::new(GraySwanHook { guard })))
}

vendor_hook!(GraySwanHook { guard: GraySwanGuardrail }; "GraySwanGuardrail";
(inputs, data, input_type, log) {
    let dynamic = self.guard.base.dynamic_request_body_params(&*data)?;
    let encoded = serde_json::to_vec(&dynamic)
        .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
    let metadata: GraySwanDynamicParams = serde_json::from_slice(&encoded)
        .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
    let (request_history, tools) = match input_type {
        GuardrailInputType::Response => (
            array_rows(data.get("messages")),
            array_rows(data.get("tools")),
        ),
        GuardrailInputType::Request => (Vec::new(), Vec::new()),
    };
    let gray_input = GraySwanInput {
        texts: inputs.texts.clone().unwrap_or_default(),
        tool_calls: inputs.tool_calls.clone().unwrap_or_default(),
        tools,
        metadata,
        request_history,
    };
    let outcome = self
        .guard
        .apply_guardrail(
            gray_input,
            input_type,
            RequestContext {
                request_data: &mut *data,
                log_target: log,
            },
        )
        .await;
    match outcome {
        Ok(result) => match result.verdict {
            GraySwanVerdict::Pass | GraySwanVerdict::Monitored { .. } => Ok(inputs),
            GraySwanVerdict::Replaced { .. } => {
                let mut replaced = inputs;
                replaced.texts = Some(result.texts);
                Ok(replaced)
            }
            GraySwanVerdict::ShortCircuited { violation_message } => Err(self
                .guard
                .base
                .passthrough_failure(&violation_message, &*data, None, None)),
        },
        Err(error) => Err(error_failure(&error)),
    }
});

pub(super) fn array_rows(value: Option<&GuardrailValue>) -> Vec<GuardrailValue> {
    match value {
        Some(GuardrailValue::Array(rows)) => rows.clone(),
        _ => Vec::new(),
    }
}

pub(super) fn optional_flag(value: Option<bool>) -> GuardrailValue {
    value.map_or(GuardrailValue::Null, GuardrailValue::Boolean)
}

pub(super) fn error_failure(error: &GraySwanGuardrailAPIError) -> GuardrailFailure {
    let status = error.http_status().as_u16();
    let Some(GraySwanFailure::Blocked {
        violation_location,
        violation,
        violated_rules,
        mutation,
        ipi,
        ..
    }) = &error.cause
    else {
        return GuardrailFailure::Http {
            status,
            detail: error.to_string(),
        };
    };
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        GuardrailValue::Text(GRAYSWAN_BLOCK_ERROR_MSG.to_owned()),
    );
    detail.insert(
        "violation_location".to_owned(),
        GuardrailValue::Text((*violation_location).to_owned()),
    );
    detail.insert("violation".to_owned(), GuardrailValue::Decimal(*violation));
    detail.insert(
        "violated_rules".to_owned(),
        GuardrailValue::Array(violated_rules.clone()),
    );
    detail.insert("mutation".to_owned(), optional_flag(*mutation));
    detail.insert("ipi".to_owned(), optional_flag(*ipi));
    GuardrailFailure::HttpObject { status, detail }
}

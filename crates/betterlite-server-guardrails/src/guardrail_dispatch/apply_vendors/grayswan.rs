use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::grayswan::GraySwanGuardrail;
use betterlite_guardrails::grayswan::error::{
    GRAYSWAN_BLOCK_ERROR_MSG, GraySwanFailure, GraySwanGuardrailAPIError,
};
use betterlite_guardrails::grayswan::grayswan_monitoring::RequestContext;
use betterlite_guardrails::grayswan::wire::{
    GraySwanDynamicParams, GraySwanInput, GraySwanResult, GraySwanVerdict,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::third_party_init_a::grayswan::GraySwanArgs;
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE,
};
use indexmap::IndexMap;
use std::collections::BTreeMap;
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

struct GraySwanHook {
    guard: GraySwanGuardrail,
}

impl GraySwanHook {
    fn gray_input(
        &self,
        inputs: &super::GuardrailApiInputs,
        data: &super::Object,
    ) -> Result<GraySwanInput, GuardrailFailure> {
        let dynamic = self.guard.base.dynamic_request_body_params(data)?;
        let encoded = serde_json::to_vec(&dynamic)
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        let metadata: GraySwanDynamicParams =
            serde_path_to_error::deserialize(&mut serde_json::Deserializer::from_slice(&encoded))
                .map_err(|error| GuardrailFailure::Http {
                status: 400,
                detail: format!("extra_body.{}: {}", error.path(), error.inner()),
            })?;
        Ok(GraySwanInput {
            texts: inputs.texts.clone().unwrap_or_default(),
            tool_calls: inputs.tool_calls.clone().unwrap_or_default(),
            tools: Vec::new(),
            metadata,
            request_history: Vec::new(),
        })
    }

    fn verdict_outcome(
        &self,
        inputs: super::GuardrailApiInputs,
        data: &super::Object,
        result: GraySwanResult,
    ) -> Result<super::GuardrailApiInputs, GuardrailFailure> {
        match result.verdict {
            GraySwanVerdict::Pass | GraySwanVerdict::Monitored { .. } => Ok(inputs),
            GraySwanVerdict::Replaced { .. } => {
                let mut replaced = inputs;
                replaced.texts = Some(result.texts);
                Ok(replaced)
            }
            GraySwanVerdict::ShortCircuited { violation_message } => Err(self
                .guard
                .base
                .passthrough_failure(&violation_message, data, None, None)),
        }
    }
}

impl super::VendorHook for GraySwanHook {
    fn class_name(&self) -> &'static str {
        "GraySwanGuardrail"
    }

    fn overrides(&self) -> super::HookOverrides {
        super::APPLY_ONLY
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        let settings = &self.guard.settings;
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(settings.streaming_end_of_stream_only),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(u64::from(settings.streaming_sampling_rate)),
            ),
        ])
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: super::GuardrailApiInputs,
        data: &'call mut super::Object,
        input_type: super::GuardrailInputType,
        log: Option<&'call mut super::GuardrailLogTarget>,
    ) -> super::HookFuture<'call, super::GuardrailApiInputs> {
        Box::pin(async move {
            let gray_input = self.gray_input(&inputs, &*data)?;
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
                Ok(result) => self.verdict_outcome(inputs, &*data, result),
                Err(error) => Err(error_failure(&error)),
            }
        })
    }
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
    detail.insert(
        "mutation".to_owned(),
        mutation.map_or(GuardrailValue::Null, GuardrailValue::Boolean),
    );
    detail.insert(
        "ipi".to_owned(),
        ipi.map_or(GuardrailValue::Null, GuardrailValue::Boolean),
    );
    GuardrailFailure::HttpObject { status, detail }
}

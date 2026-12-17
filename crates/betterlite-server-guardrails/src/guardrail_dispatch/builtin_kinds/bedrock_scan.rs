use super::bedrock_convert::{convert, failed, guardrail_to_hook};
use super::bedrock_runtime::ProductionHookRuntime;
use super::scan_cache::{SCAN_CACHE_TTL_SECONDS, UsageScanCache};
use betterlite_bedrock::guardrail_hooks::{
    errors::HookFailure,
    runtime::{ScanCall, ScanSource},
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::bedrock_apply::make_bedrock_api_request;
use betterlite_guardrails::bedrock_checks::request::ChecksScan;
use betterlite_guardrails::bedrock_incremental_guardrail::batch::{
    BatchInvocation, apply_guardrail as apply_batch,
};
use betterlite_guardrails::bedrock_message_selection::wire::{
    Message as WireMessage, ModelResponse,
};
use betterlite_guardrails::bedrock_records::Source;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::{
    failure::GuardrailFailure,
    inputs::{GuardrailApiInputs, GuardrailLogTarget},
};
use betterlite_guardrails::guardrail_message_scope::Object;
use std::sync::Arc;
pub(super) async fn apply_batch_guardrail(
    runtime: &ProductionHookRuntime,
    inputs: GuardrailApiInputs,
    data: &mut Object,
    input_type: GuardrailInputType,
    log: Option<&mut GuardrailLogTarget>,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let cache = UsageScanCache {
        cache: Arc::clone(&runtime.usage_cache),
    };
    let mut invocation = BatchInvocation {
        api: runtime.invocation(data, log),
        cache: &cache,
        cache_ttl_seconds: SCAN_CACHE_TTL_SECONDS,
        tool_results_only: false,
    };
    Box::pin(apply_batch(
        &mut invocation,
        inputs,
        input_type,
        &runtime.aws,
        &runtime.client,
    ))
    .await
}
pub(super) async fn scan_call(
    runtime: &ProductionHookRuntime,
    call: ScanCall<'_>,
) -> Result<GuardrailValue, HookFailure> {
    let ScanCall {
        source,
        messages,
        response,
        request_data,
        event,
    } = call;
    let wire_messages = messages
        .map(|items| {
            convert::<Vec<WireMessage>, _>(items)
                .ok_or_else(|| failed("the Bedrock scan messages could not be encoded"))
        })
        .transpose()?;
    let wire_response = response
        .map(|items| {
            convert::<ModelResponse, _>(items)
                .ok_or_else(|| failed("the Bedrock scan response could not be decoded"))
        })
        .transpose()?;
    let scan = ChecksScan {
        source: match source {
            ScanSource::Input => Source::Input,
            ScanSource::Output => Source::Output,
        },
        messages: wire_messages.as_deref(),
        response: wire_response.as_ref(),
        logging_event_type: Some(event),
    };
    let mut invocation = runtime.invocation(request_data, None);
    let scanned = Box::pin(make_bedrock_api_request(
        &mut invocation,
        scan,
        &runtime.aws,
        &runtime.client,
    ))
    .await
    .map_err(guardrail_to_hook)?;
    convert(&scanned).ok_or_else(|| failed("the Bedrock guardrail response could not be encoded"))
}

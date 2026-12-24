use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::bedrock_decisions::value::json_to_value;
use betterlite_guardrails::content_filter::risk_scoring::GuardrailStatus;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_records::metadata::add_guardrail_record;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailRecordContext, GuardrailRecordInput, GuardrailStatus as RecordStatus,
};
use betterlite_guardrails::judge::apply::{JudgeInputs, RequestData, RequestMetadata};
use betterlite_guardrails::judge::error::JudgeError;
use betterlite_guardrails::judge::hooks::{EventHookConfig, GuardrailEventHook};
use betterlite_guardrails::judge::record::JudgeGuardrailRecord;
use betterlite_guardrails::judge::verdict::{EvalInformation, EvaluationInformation};
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::judge::JudgeHook;

const EVAL_KEY: &str = "eval_information";

// The judge reads typed messages and writes typed metadata, so only those cross; the caller's inputs come back as sent
pub(super) async fn judge_apply(
    hook: &JudgeHook,
    inputs: GuardrailApiInputs,
    data: &mut Object,
    input_type: GuardrailInputType,
    log: Option<&mut GuardrailLogTarget>,
) -> Result<GuardrailApiInputs, GuardrailFailure> {
    let judged = JudgeInputs {
        texts: inputs.texts.clone(),
        structured_messages: retyped(inputs.structured_messages.as_ref())?,
        rest: BTreeMap::new(),
    };
    let mut request = RequestData {
        messages: retyped(data.get("messages"))?,
        metadata: RequestMetadata::default(),
        rest: BTreeMap::new(),
    };
    let outcome = hook
        .guard
        .apply_guardrail(judged, &mut request, input_type)
        .await;
    write_back(hook, data, log, request.metadata)?;
    match outcome {
        Ok(_unchanged) => Ok(inputs),
        Err(error) => Err(judge_failure(&error)),
    }
}

fn retyped<S, T>(value: Option<&S>) -> Result<Option<T>, GuardrailFailure>
where
    S: Serialize,
    T: DeserializeOwned,
{
    let unreadable = |error: serde_json::Error| {
        GuardrailFailure::Other(format!(
            "llm_as_a_judge could not read the messages: {error}"
        ))
    };
    let Some(present) = value else {
        return Ok(None);
    };
    let encoded = serde_json::to_vec(present).map_err(unreadable)?;
    serde_json::from_slice(&encoded)
        .map(Some)
        .map_err(unreadable)
}

fn write_back(
    hook: &JudgeHook,
    data: &mut Object,
    mut log: Option<&mut GuardrailLogTarget>,
    metadata: RequestMetadata,
) -> Result<(), GuardrailFailure> {
    let evaluations = match metadata.eval_information {
        None => Vec::new(),
        Some(EvalInformation::Single(evaluation)) => vec![evaluation],
        Some(EvalInformation::Many(evaluations)) => evaluations,
    };
    for evaluation in &evaluations {
        add_evaluation(data, evaluation_value(evaluation));
    }
    for record in &metadata.guardrail_records {
        let mut context = GuardrailRecordContext {
            base: &hook.base,
            request_data: &mut *data,
            log_target: log.as_deref_mut(),
            sink: hook.sink.as_ref(),
        };
        add_guardrail_record(&mut context, record_input(record))
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
    }
    Ok(())
}

fn evaluation_value(evaluation: &EvaluationInformation) -> GuardrailValue {
    GuardrailValue::Object(BTreeMap::from([
        (
            "eval_name".to_owned(),
            GuardrailValue::Text(evaluation.eval_name.clone()),
        ),
        (
            "overall_score".to_owned(),
            GuardrailValue::Decimal(evaluation.overall_score),
        ),
        (
            "passed".to_owned(),
            GuardrailValue::Boolean(evaluation.passed),
        ),
        (
            "judge_model".to_owned(),
            GuardrailValue::Text(evaluation.judge_model.clone()),
        ),
        (
            "threshold".to_owned(),
            GuardrailValue::Decimal(evaluation.threshold),
        ),
        ("verdicts".to_owned(), json_to_value(&evaluation.verdicts)),
    ]))
}

// LiteLLM always writes eval_information under metadata, appending to a list and pairing a lone earlier entry
fn add_evaluation(data: &mut Object, entry: GuardrailValue) {
    let mut metadata = match data.remove("metadata") {
        Some(GuardrailValue::Object(fields)) => fields,
        None | Some(_) => BTreeMap::new(),
    };
    let merged = match metadata.remove(EVAL_KEY) {
        None | Some(GuardrailValue::Null) => entry,
        Some(GuardrailValue::Array(mut earlier)) => {
            earlier.push(entry);
            GuardrailValue::Array(earlier)
        }
        Some(lone) => GuardrailValue::Array(vec![lone, entry]),
    };
    metadata.insert(EVAL_KEY.to_owned(), merged);
    data.insert("metadata".to_owned(), GuardrailValue::Object(metadata));
}

fn record_input(record: &JudgeGuardrailRecord) -> GuardrailRecordInput {
    let seconds = |time: SystemTime| {
        time.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
    };
    GuardrailRecordInput {
        guardrail_response: json_to_value(&record.guardrail_response),
        guardrail_status: match record.guardrail_status {
            GuardrailStatus::Success => RecordStatus::Success,
            GuardrailStatus::GuardrailIntervened => RecordStatus::GuardrailIntervened,
            GuardrailStatus::GuardrailFailedToRespond => RecordStatus::GuardrailFailedToRespond,
        },
        start_time: Some(seconds(record.start_time)),
        end_time: Some(seconds(record.end_time)),
        duration: None,
        masked_entity_count: None,
        guardrail_provider: Some(record.guardrail_provider.clone()),
        event_type: match &record.guardrail_mode {
            EventHookConfig::Single(event) => Some(event_hooks(*event)),
            EventHookConfig::Many(_) | EventHookConfig::Mode(_) => None,
        },
        tracing_detail: None,
    }
}

const fn event_hooks(event: GuardrailEventHook) -> GuardrailEventHooks {
    match event {
        GuardrailEventHook::PreCall => GuardrailEventHooks::PreCall,
        GuardrailEventHook::PostCall => GuardrailEventHooks::PostCall,
        GuardrailEventHook::DuringCall => GuardrailEventHooks::DuringCall,
        GuardrailEventHook::LoggingOnly => GuardrailEventHooks::LoggingOnly,
        GuardrailEventHook::PreMcpCall => GuardrailEventHooks::PreMcpCall,
        GuardrailEventHook::DuringMcpCall => GuardrailEventHooks::DuringMcpCall,
        GuardrailEventHook::PostMcpCall => GuardrailEventHooks::PostMcpCall,
        GuardrailEventHook::RealtimeInputTranscription => {
            GuardrailEventHooks::RealtimeInputTranscription
        }
    }
}

// LiteLLM raises HTTPException(422) with the score detail in this key order
fn judge_failure(error: &JudgeError) -> GuardrailFailure {
    let status = error.status_code().as_u16();
    if let JudgeError::Blocked { detail } = error {
        return GuardrailFailure::HttpObject {
            status,
            detail: IndexMap::from([
                (
                    "error".to_owned(),
                    GuardrailValue::Text(detail.error.clone()),
                ),
                (
                    "overall_score".to_owned(),
                    GuardrailValue::Decimal(detail.overall_score),
                ),
                (
                    "threshold".to_owned(),
                    GuardrailValue::Decimal(detail.threshold),
                ),
                ("verdicts".to_owned(), json_to_value(&detail.verdicts)),
            ]),
        };
    }
    GuardrailFailure::Http {
        status,
        detail: error.to_string(),
    }
}

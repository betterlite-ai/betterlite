use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::metadata_bucket;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineStep, PipelineStepResult, StepOutcome,
};
use serde_json::Number;

use super::error::PipelineExecError;

// LiteLLM's standard_logging_guardrail_information, the per-guardrail records this module moves around
pub const RECORDS_KEY: &str = "standard_logging_guardrail_information";

// B206's get_metadata_variable_name_from_kwargs, over B206's bucket read
#[must_use]
pub fn metadata_key(data: &RequestData) -> &'static str {
    if data.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    }
}

// LiteLLM's _recorded_guardrail_information: an absent bucket or a value that is not a list reads as empty
#[must_use]
pub fn recorded_guardrail_information(data: &RequestData) -> &[GuardrailValue] {
    match metadata_bucket(data) {
        Some(GuardrailValue::Object(fields)) => match fields.get(RECORDS_KEY) {
            Some(GuardrailValue::Array(entries)) => entries,
            _ => &[],
        },
        _ => &[],
    }
}

// LiteLLM's _append_guardrail_information: get or create the bucket, extend its list, else store a new one
pub fn append_guardrail_information(data: &mut RequestData, entries: &[GuardrailValue]) {
    if entries.is_empty() {
        return;
    }
    let key = metadata_key(data);
    if !matches!(data.get(key), Some(GuardrailValue::Object(_))) {
        data.insert(key.to_owned(), GuardrailValue::Object(BTreeMap::new()));
    }
    let Some(GuardrailValue::Object(fields)) = data.get_mut(key) else {
        return;
    };
    match fields.get_mut(RECORDS_KEY) {
        Some(GuardrailValue::Array(recorded)) => recorded.extend(entries.iter().cloned()),
        _ => {
            fields.insert(
                RECORDS_KEY.to_owned(),
                GuardrailValue::Array(entries.to_vec()),
            );
        }
    }
}

// LiteLLM's _carry_working_guardrail_information: the working entries the request does not hold yet
pub fn carry_guardrail_records(working: &RequestData, data: &mut RequestData) {
    let existing: Vec<GuardrailValue> = recorded_guardrail_information(data).to_vec();
    let missing: Vec<GuardrailValue> = recorded_guardrail_information(working)
        .iter()
        .filter(|entry| !existing.contains(entry))
        .cloned()
        .collect();
    append_guardrail_information(data, &missing);
}

// LiteLLM's _restore_request_guardrails: put the request's own activation list back and drop the per-step override
#[must_use]
pub fn restore_request_guardrails(working: &RequestData, request: &RequestData) -> RequestData {
    let Some(GuardrailValue::Object(working_metadata)) = working.get("metadata") else {
        return working.clone();
    };
    let request_metadata = match request.get("metadata") {
        Some(GuardrailValue::Object(fields)) => Some(fields),
        _ => None,
    };
    let original = request_metadata
        .and_then(|fields| fields.get("guardrails"))
        .filter(|value| !matches!(value, GuardrailValue::Null));
    let stripped: BTreeMap<String, GuardrailValue> = working_metadata
        .iter()
        .filter(|(name, _value)| name.as_str() != "guardrails")
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut restored = working.clone();
    if let Some(original) = original {
        let mut metadata = stripped;
        metadata.insert("guardrails".to_owned(), original.clone());
        restored.insert("metadata".to_owned(), GuardrailValue::Object(metadata));
        return restored;
    }
    if stripped.is_empty() && request_metadata.is_none() {
        restored.remove("metadata");
        return restored;
    }
    restored.insert("metadata".to_owned(), GuardrailValue::Object(stripped));
    restored
}

// LiteLLM's _allow_result: the restored data when the pipeline changed it, else none
#[must_use]
pub fn allow_result(
    step_results: Vec<PipelineStepResult>,
    working: &RequestData,
    request: &RequestData,
) -> PipelineExecutionResult {
    let restored = restore_request_guardrails(working, request);
    let modified_data = (restored != *request).then(|| policy_object(&restored));
    PipelineExecutionResult {
        terminal_action: PipelineAction::Allow,
        step_results,
        modified_data,
        error_message: None,
        modify_response_message: None,
        original_exception: None,
    }
}

// LiteLLM's _pipeline_action_for_outcome: an error without on_error falls back to on_fail
#[must_use]
pub fn action_for_outcome(step: &PipelineStep, outcome: StepOutcome) -> PipelineAction {
    match outcome {
        StepOutcome::Pass => step.on_pass,
        StepOutcome::Fail => step.on_fail,
        StepOutcome::Error => match step.on_error {
            Some(action) => action,
            None => step.on_fail,
        },
    }
}

// LiteLLM's _extract_error_message: str(HTTPException) keeps the status and the separator even without a detail
#[must_use]
pub fn extract_error_message(failure: &GuardrailFailure) -> String {
    match failure {
        GuardrailFailure::ModifyResponse(modified) => modified.message.clone(),
        GuardrailFailure::Http { detail, .. } if !detail.is_empty() => detail.clone(),
        GuardrailFailure::Http { status, .. } => format!("{status}: "),
        GuardrailFailure::HttpObject { status, detail } if detail.is_empty() => {
            format!("{status}: {failure}")
        }
        GuardrailFailure::GuardrailRaised { .. }
        | GuardrailFailure::BlockedPii { .. }
        | GuardrailFailure::SensitiveDataRoute(_)
        | GuardrailFailure::HttpObject { .. }
        | GuardrailFailure::Undeliverable(_)
        | GuardrailFailure::Other(_) => failure.to_string(),
    }
}

// LiteLLM's data["metadata"]["guardrails"] = [step.guardrail] in _prepare_hook_input
pub fn set_step_guardrails(
    data: &mut RequestData,
    guardrail: &str,
) -> Result<(), PipelineExecError> {
    let bucket = data
        .entry("metadata".to_owned())
        .or_insert_with(|| GuardrailValue::Object(BTreeMap::new()));
    let GuardrailValue::Object(fields) = bucket else {
        return Err(PipelineExecError::MetadataNotObject);
    };
    fields.insert(
        "guardrails".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Text(guardrail.to_owned())]),
    );
    Ok(())
}

// LiteLLM's data.get("response"); a Python None and a JSON null both read as no response
#[must_use]
pub fn response_data(data: &RequestData) -> Option<GuardrailValue> {
    match data.get("response") {
        None | Some(GuardrailValue::Null) => None,
        Some(response) => Some(response.clone()),
    }
}

// A GuardrailValue as the policy result's JSON tree, the shape B3240's result types hold
#[must_use]
pub fn policy_json(value: &GuardrailValue) -> JsonValue {
    match value {
        GuardrailValue::Null => JsonValue::Null,
        GuardrailValue::Boolean(flag) => JsonValue::Bool(*flag),
        GuardrailValue::SignedInteger(number) => JsonValue::Number(Number::from(*number)),
        GuardrailValue::UnsignedInteger(number) => JsonValue::Number(Number::from(*number)),
        GuardrailValue::Decimal(number) => {
            Number::from_f64(*number).map_or(JsonValue::Null, JsonValue::Number)
        }
        GuardrailValue::Text(text) => JsonValue::String(text.clone()),
        GuardrailValue::Array(items) => JsonValue::Array(items.iter().map(policy_json).collect()),
        GuardrailValue::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), policy_json(value)))
                .collect(),
        ),
    }
}

#[must_use]
pub fn policy_object(data: &RequestData) -> JsonValue {
    JsonValue::Object(
        data.iter()
            .map(|(name, value)| (name.clone(), policy_json(value)))
            .collect(),
    )
}

// LiteLLM's working data shares the request's record list, so this bookkeeping writes each append back into it
pub struct SharedInformation {
    key: Option<&'static str>,
    entries: Vec<GuardrailValue>,
}

impl SharedInformation {
    #[must_use]
    pub fn at_entry(data: &RequestData) -> Self {
        let key = metadata_key(data);
        let existed = matches!(
            data.get(key),
            Some(GuardrailValue::Object(fields))
                if matches!(fields.get(RECORDS_KEY), Some(GuardrailValue::Array(_)))
        );
        Self {
            key: existed.then_some(key),
            entries: recorded_guardrail_information(data).to_vec(),
        }
    }

    // The list a step grew is the one channel back to the request; a list that was replaced is left alone
    pub fn sync(&mut self, working: &mut RequestData, data: &mut RequestData) {
        let Some(key) = self.key else {
            return;
        };
        let grown = self.grow_from(working, key);
        let grown = self.grow_from(data, key) || grown;
        if !grown {
            return;
        }
        Self::write_prefix(working, key, &self.entries);
        Self::write_prefix(data, key, &self.entries);
    }

    fn grow_from(&mut self, source: &RequestData, key: &str) -> bool {
        let Some(list) = Self::list(source, key) else {
            return false;
        };
        if list.len() <= self.entries.len() || !list.starts_with(&self.entries) {
            return false;
        }
        self.entries = list.to_vec();
        true
    }

    fn list<'source>(
        source: &'source RequestData,
        key: &str,
    ) -> Option<&'source Vec<GuardrailValue>> {
        match source.get(key) {
            Some(GuardrailValue::Object(fields)) => match fields.get(RECORDS_KEY) {
                Some(GuardrailValue::Array(entries)) => Some(entries),
                _ => None,
            },
            _ => None,
        }
    }

    fn write_prefix(source: &mut RequestData, key: &str, entries: &[GuardrailValue]) {
        let Some(GuardrailValue::Object(fields)) = source.get_mut(key) else {
            return;
        };
        let Some(GuardrailValue::Array(list)) = fields.get_mut(RECORDS_KEY) else {
            return;
        };
        if !entries.starts_with(list.as_slice()) {
            return;
        }
        *list = entries.to_vec();
    }
}

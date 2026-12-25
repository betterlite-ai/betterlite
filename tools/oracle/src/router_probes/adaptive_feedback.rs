use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_openai::chat::ToolCall;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_feedback::AdaptiveFeedback;
use betterlite_router::adaptive_feedback::observation::{
    AssistantObservation, CallObservation, ObservedMessage, SUCCESS_STATUS, failure_status,
    response_headers,
};
use betterlite_router::adaptive_feedback::record::RecordedCall;
use betterlite_router::adaptive_feedback::snapshot::PersistableSessionSnapshot;
use serde::{Deserialize, Serialize};

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub router_name: String,
    pub available_models: Vec<String>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    Success(SuccessStep),
    Failure(FailureStep),
    Headers(HeadersStep),
    Bulk(BulkStep),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuccessStep {
    pub at_millis: u64,
    pub litellm_params: Option<Json>,
    #[serde(default)]
    pub messages: Vec<ObservedMessage>,
    pub response: Option<Response>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureStep {
    pub at_millis: u64,
    pub litellm_params: Option<Json>,
    #[serde(default)]
    pub messages: Vec<ObservedMessage>,
    pub response: Option<Response>,
    pub response_status: Option<i64>,
    pub exception_status: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadersStep {
    pub metadata: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkStep {
    pub at_millis: u64,
    pub prefix: String,
    pub count: u32,
    pub model_name: String,
    pub request_type: RequestType,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub steps: Vec<StepOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepOutput {
    Record {
        state_deltas: Vec<DeltaRow>,
        sessions: Vec<SessionRow>,
    },
    Headers {
        headers: Option<BTreeMap<String, String>>,
    },
    Bulk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeltaRow {
    pub request_type: String,
    pub model_name: String,
    pub d_alpha: String,
    pub d_beta: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRow {
    pub session_id: String,
    pub router_name: String,
    pub model_name: String,
    pub classified_type: String,
    pub misalignment_count: i64,
    pub stagnation_count: i64,
    pub disengagement_count: i64,
    pub satisfaction_count: i64,
    pub failure_count: i64,
    pub loop_count: i64,
    pub exhaustion_count: i64,
    pub turn_count: i64,
    pub last_processed_turn: i64,
    pub clean_credit_awarded: bool,
    pub terminal_status: Option<i64>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let mut service = AdaptiveFeedback::new(input.router_name.clone()).map_err(|error| {
        OperationError::InvalidRequest {
            message: error.to_string(),
        }
    })?;
    let mut steps = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        steps.push(run_step(&mut service, input, step));
    }
    Ok(ProbeOutput::AdaptiveFeedback(Output { steps }))
}

fn run_step(service: &mut AdaptiveFeedback, input: &Input, step: &Step) -> StepOutput {
    match step {
        Step::Success(success) => {
            let observation = call_observation(
                success.litellm_params.clone(),
                &success.messages,
                success.response.clone(),
                None,
                None,
            );
            let recorded = service.record(&observation, SUCCESS_STATUS, success.at_millis);
            record_output(recorded.as_ref(), input)
        }
        Step::Failure(failure) => {
            let observation = call_observation(
                failure.litellm_params.clone(),
                &failure.messages,
                failure.response.clone(),
                failure.response_status,
                failure.exception_status,
            );
            let status = failure_status(failure.response_status, failure.exception_status);
            let recorded = service.record(&observation, status, failure.at_millis);
            record_output(recorded.as_ref(), input)
        }
        Step::Headers(headers) => run_headers(headers),
        Step::Bulk(bulk) => {
            run_bulk(service, bulk);
            StepOutput::Bulk
        }
    }
}

fn run_headers(step: &HeadersStep) -> StepOutput {
    StepOutput::Headers {
        headers: response_headers(step.metadata.as_ref()),
    }
}

fn run_bulk(service: &mut AdaptiveFeedback, step: &BulkStep) {
    let prefix = step.prefix.as_str();
    for index in 0..step.count {
        let session_id = format!("{prefix}{index}");
        service.get_or_create_session_state(
            &session_id,
            &step.model_name,
            step.request_type,
            step.at_millis,
        );
    }
}

fn call_observation(
    litellm_params: Option<Json>,
    messages: &[ObservedMessage],
    response: Option<Response>,
    response_status: Option<i64>,
    exception_status: Option<i64>,
) -> CallObservation {
    CallObservation {
        litellm_params,
        messages: messages.to_vec(),
        response: response.map(|answer| AssistantObservation {
            content: answer.content,
            tool_calls: answer.tool_calls,
        }),
        response_status,
        exception_status,
    }
}

fn record_output(call: Option<&RecordedCall>, input: &Input) -> StepOutput {
    let Some(recorded) = call else {
        return StepOutput::Record {
            state_deltas: Vec::new(),
            sessions: Vec::new(),
        };
    };
    let state_deltas = recorded
        .turn
        .bandit_deltas
        .iter()
        .filter(|delta| !delta.values.is_zero())
        .filter(|delta| input.available_models.contains(&delta.model_name))
        .map(|delta| DeltaRow {
            request_type: delta.request_type.to_string(),
            model_name: delta.model_name.clone(),
            d_alpha: format!("{:.6}", delta.values.alpha),
            d_beta: format!("{:.6}", delta.values.beta),
        })
        .collect();
    let sessions = recorded.turn.snapshots.iter().map(session_row).collect();
    StepOutput::Record {
        state_deltas,
        sessions,
    }
}

fn session_row(snapshot: &PersistableSessionSnapshot) -> SessionRow {
    SessionRow {
        session_id: snapshot.session_id.clone(),
        router_name: snapshot.router_name.clone(),
        model_name: snapshot.model_name.clone(),
        classified_type: snapshot.classified_type.to_string(),
        misalignment_count: snapshot.misalignment_count,
        stagnation_count: snapshot.stagnation_count,
        disengagement_count: snapshot.disengagement_count,
        satisfaction_count: snapshot.satisfaction_count,
        failure_count: snapshot.failure_count,
        loop_count: snapshot.loop_count,
        exhaustion_count: snapshot.exhaustion_count,
        turn_count: snapshot.turn_count,
        last_processed_turn: snapshot.last_processed_turn,
        clean_credit_awarded: snapshot.clean_credit_awarded,
        terminal_status: snapshot.terminal_status,
    }
}

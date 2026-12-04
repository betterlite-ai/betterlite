use std::sync::Arc;

use betterlite_core::api::responses_mcp_stream_round::error::StreamError;
use betterlite_core::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use betterlite_core::api::responses_mcp_stream_round::step::{RoundEvent, RoundStep};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use super::scenario::{Advance, Operation, RecordingLog, Scenario, build_round};
use super::state::state_value;

pub(super) fn run_scenario(
    runtime: &Runtime,
    operation: Operation,
    scenario: &Scenario,
) -> Result<Value, Box<HelperError>> {
    let log = Arc::new(RecordingLog::default());
    let mut round = build_round(scenario, &log)?;
    let mut events = Vec::new();
    let mut actions = Vec::new();
    if scenario.emit_error_frame {
        round.last_sequence_number = scenario.last_sequence_number;
        round.stream_error = scenario.frame_error.as_ref().map(|failure| StreamError {
            status_code: failure.status_code,
            message: failure.message.clone(),
        });
        events.push(serde_json::to_value(round.make_stream_error_event()).or_value_error()?);
    } else if operation != Operation::ConstructorDefaultsAndHeaders {
        drive(
            runtime,
            &mut round,
            &scenario.advances,
            &mut events,
            &mut actions,
        )?;
    }
    Ok(json!({
        "events": events,
        "actions": actions,
        "state": state_value(&round)?,
        "diagnostics": log.diagnostics(),
    }))
}

fn drive(
    runtime: &Runtime,
    round: &mut ResponsesMcpStreamRound,
    advances: &[Advance],
    events: &mut Vec<Value>,
    actions: &mut Vec<Value>,
) -> Result<(), Box<HelperError>> {
    let mut scripts = advances.iter();
    let mut pending: Option<RoundStep> = None;
    loop {
        let step = match pending.take() {
            Some(step) => step,
            None => runtime.block_on(round.next_step()).or_value_error()?,
        };
        match step {
            RoundStep::Emit(event) => events.push(record(round, &event)?),
            RoundStep::ExecuteTools(response) => {
                actions.push(json!({"kind": "execute_tools", "response_id": response.id}));
                let advance = scripts
                    .next()
                    .ok_or_else(|| {
                        String::from("the round wants more advances than the case scripts")
                    })
                    .or_value_error()?;
                pending = Some(
                    runtime
                        .block_on(round.advance(advance.supplied()?))
                        .or_value_error()?,
                );
            }
            RoundStep::Finished => {
                // __anext__'s finished tail: a pending stream error still yields one error frame.
                if round.stream_error.is_some() && !round.error_event_emitted {
                    round.error_event_emitted = true;
                    let frame = RoundEvent::Base(round.make_stream_error_event());
                    events.push(record(round, &frame)?);
                }
                actions.push(json!({"kind": "finished"}));
                return Ok(());
            }
        }
    }
}

// __anext__'s sequence bookkeeping around every frame the iterator hands out.
fn record(
    round: &mut ResponsesMcpStreamRound,
    event: &RoundEvent,
) -> Result<Value, Box<HelperError>> {
    let mut value = serde_json::to_value(event).or_value_error()?;
    if let Some(sequence) = value.get("sequence_number").and_then(Value::as_i64) {
        if sequence <= round.last_sequence_number && round.last_sequence_number > 0_i64 {
            round.last_sequence_number = round.last_sequence_number.saturating_add(1_i64);
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    String::from("sequence_number"),
                    Value::from(round.last_sequence_number),
                );
            }
        } else if sequence > round.last_sequence_number {
            round.last_sequence_number = sequence;
        }
    }
    Ok(value)
}

use betterlite_mcp::faults::classify::{
    RejectedReply, classify_dcr_rejection, classify_token_rejection,
};
use betterlite_mcp::faults::list_outcomes::{
    ListFailure, OutcomeWireValue, ServerListFault, ServerListOk, ServerOutcome,
    classify_list_exception, list_failure_carrier, list_fault_http_status, outcome_wire_value,
    upstream_auth_challenge,
};
use betterlite_mcp::faults::render::{dcr_fault_detail, render_token_fault};
use betterlite_mcp::faults::types::CredentialSource;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Token(TokenInput),
    Dcr(DcrInput),
    List {
        failure: ListFailure,
        suppress_challenge: bool,
    },
    Outcome {
        fault: Option<ServerListFault>,
        tool_count: usize,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TokenInput {
    status: u16,
    body: String,
    source: CredentialSource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DcrInput {
    status: u16,
    body: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let fault = match input {
            Input::Token(token) => {
                let rejected = RejectedReply {
                    status: token.status,
                    body: &token.body,
                };
                classify_token_rejection(rejected, token.source, "oracle")
            }
            Input::Dcr(dcr) => {
                let rejected = RejectedReply {
                    status: dcr.status,
                    body: &dcr.body,
                };
                classify_dcr_rejection(rejected, "oracle")
            }
            Input::List {
                failure,
                suppress_challenge,
            } => {
                return Ok(json!({
                    "fault": classify_list_exception(failure),
                    "challenge": upstream_auth_challenge(failure),
                    "carrier": list_failure_carrier(failure, "server", *suppress_challenge),
                }));
            }
            Input::Outcome { fault, tool_count } => {
                let (wire, http) = outcome_fields(*fault, *tool_count);
                return Ok(json!({"wire": wire, "http": http}));
            }
        };
        let reply = render_token_fault(&fault);
        Ok(
            json!({"status": reply.status, "body": reply.body, "headers": reply.headers, "dcr": dcr_fault_detail(&fault)}),
        )
    }
}

fn outcome_fields(
    fault: Option<ServerListFault>,
    tool_count: usize,
) -> (OutcomeWireValue, Option<u16>) {
    let outcome = fault.map_or(
        ServerOutcome::Ok(ServerListOk { tool_count }),
        ServerOutcome::Fault,
    );
    (
        outcome_wire_value(&outcome),
        fault.as_ref().map(list_fault_http_status),
    )
}

mod tests;

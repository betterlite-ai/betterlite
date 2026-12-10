use betterlite_core::agents::card::AgentCard;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::agent_endpoints::agent_writes::card::AgentCardMergeError;
use betterlite_server_mcp::agent_endpoints::agent_writes::card::merged_agent_card;
use serde::Deserialize;

mod tests;

// _build_merged_agent_card: the upstream card merged with the proxy url, named by its own name or the agent name
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    upstream: AgentCard,
    agent_id: String,
    proxy_base: String,
    agent_name: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let merged = merged_agent_card(
            &input.upstream,
            &input.agent_id,
            &input.proxy_base,
            &input.agent_name,
        );
        let card = match merged {
            Ok(card) => card,
            Err(AgentCardMergeError::UnsupportedProtocolVersion { version }) => {
                return Err(unsupported_protocol_version(version));
            }
            Err(error @ AgentCardMergeError::Convert(_)) => {
                return Err::<serde_json::Value, _>(error).or_value_error();
            }
        };
        serde_json::to_value(card).or_value_error()
    }
}

fn unsupported_protocol_version(version: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("HTTPException"),
        status: Some(400),
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: format!("Unsupported protocolVersion '{version}'. Supported versions: 0.3, 1.0."),
    })
}

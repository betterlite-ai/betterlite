mod answers;
mod replay;

use std::collections::BTreeMap;

use self::answers::{
    call_tool_branch, context_answer, discover_branch, get_prompt_branch, list_prompts_branch,
    list_resources_branch, list_tools_branch, read_resource_branch, templates_branch,
};
use self::replay::{Compat, Input, Replay};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::ops_gateway::context::{PrepareInput, prepare_context};
use betterlite_server::mcp::ops_gateway::dispatch::GatewayOperations;
use secrecy::SecretString;
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(answer(input))
    }
}

async fn answer(input: &Input) -> HelperResult {
    let context = prepare_context(prepare_input(input));
    let operations =
        GatewayOperations::new(Replay { input }, configured(), PrefixPolicy::default());
    let operation = input.operation.as_str();
    match operation {
        "prepare_context" => Ok(context_answer(&context)),
        "discover" => discover_branch(&operations, &context).await,
        "list_tools" => list_tools_branch(&operations, &context).await,
        "list_prompts" => list_prompts_branch(&operations, &context).await,
        "list_resources" => list_resources_branch(&operations, &context).await,
        "list_resource_templates" => templates_branch(&operations, &context).await,
        "get_prompt" => get_prompt_branch(&operations, &context, input).await,
        "read_resource" => read_resource_branch(&operations, &context, input).await,
        "call_tool" => call_tool_branch(&operations, &context, input).await,
        _ => Err(format!("unknown operation {operation}")).or_value_error(),
    }
}

fn prepare_input(input: &Input) -> PrepareInput {
    let context = &input.context;
    PrepareInput {
        user_api_key_auth: None,
        mcp_auth_header: None,
        mcp_servers: context.mcp_servers.clone(),
        mcp_server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: context.trace_id.as_ref().map(|trace| {
            BTreeMap::from([(
                "x-litellm-trace-id".to_owned(),
                SecretString::from(trace.clone()),
            )])
        }),
        client_ip: context.client_ip.clone(),
        mcp_proxy_mode: context.mcp_proxy_mode,
        wire_compat: match context.wire_compat {
            Compat::Legacy => WireCompat::Legacy,
            Compat::Modern => WireCompat::Modern,
        },
        protocol_version: context.protocol_version.clone(),
    }
}

fn configured() -> Vec<SpecVersion> {
    vec![
        SpecVersion::Nov2024,
        SpecVersion::Mar2025,
        SpecVersion::Jun2025,
        SpecVersion::Nov2025,
    ]
}

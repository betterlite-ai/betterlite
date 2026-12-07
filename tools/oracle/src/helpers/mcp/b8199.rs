mod answers;
mod replay;

use std::collections::BTreeMap;

use self::answers::{
    Projection, context_answer, project_discover, project_prompt, project_prompts,
    project_resource, project_resources, project_templates, project_tool_call, project_tools, run,
};
use self::replay::{Compat, Input, Replay};
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::hook_payloads::ToolArguments;
use betterlite_server::mcp::ops_gateway::context::{PrepareInput, prepare_context};
use betterlite_server::mcp::ops_gateway::dispatch::GatewayOperations;
use betterlite_server::mcp::ops_gateway::operation::{CallToolParams, GatewayOperation};
use secrecy::SecretString;
use serde_json::json;
use tokio::runtime::Builder;
use url::Url;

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
    if input.operation == "prepare_context" {
        return Ok(context_answer(&context));
    }
    let operations =
        GatewayOperations::new(Replay { input }, configured(), PrefixPolicy::default());
    let (operation, project) = operation_for(input)?;
    run(
        &operations,
        &context,
        operation,
        input.operation.as_str(),
        project,
    )
    .await
}

fn operation_for(input: &Input) -> Result<(GatewayOperation, Projection), Box<HelperError>> {
    let (operation, project): (GatewayOperation, Projection) = match input.operation.as_str() {
        "discover" => (GatewayOperation::Discover, project_discover),
        "list_tools" => (GatewayOperation::ListTools, project_tools),
        "list_prompts" => (GatewayOperation::ListPrompts, project_prompts),
        "list_resources" => (GatewayOperation::ListResources, project_resources),
        "list_resource_templates" => (GatewayOperation::ListResourceTemplates, project_templates),
        "get_prompt" => {
            let params = GetPromptRequestParams {
                name: input.prompt.clone(),
                arguments: Some(input.call.arguments.clone()),
            };
            (GatewayOperation::GetPrompt(params), project_prompt)
        }
        "read_resource" => {
            let url = Url::parse(&input.resource).or_value_error()?;
            (GatewayOperation::ReadResource(url), project_resource)
        }
        "call_tool" => {
            let arguments: ToolArguments =
                serde_json::from_value(json!(input.call.arguments)).or_value_error()?;
            let params = CallToolParams {
                name: input.call.name.clone(),
                arguments: Some(arguments),
            };
            (GatewayOperation::CallTool(params), project_tool_call)
        }
        other => return Err(format!("unknown operation {other}")).or_value_error(),
    };
    Ok((operation, project))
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

use rmcp::RoleServer;
use rmcp::model::{ErrorData, GetPromptRequestParams, ReadResourceRequestParams};
use rmcp::service::RequestContext;

use super::super::{GatewayServer, OperationsPort};
use super::context::{ensure_not_proxy, operation_context, session_version};
use super::params::{prompt_params, resource_url};
use super::progress::host_progress;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::GatewayOperation;
use crate::mcp::ops_gateway::results::GatewayResult;

// the three listing handlers share their dispatch and their empty-list fallback
#[derive(Clone, Copy)]
pub(super) enum Listing {
    Prompts,
    Resources,
    Templates,
}

impl Listing {
    const fn operation(self) -> GatewayOperation {
        match self {
            Self::Prompts => GatewayOperation::ListPrompts,
            Self::Resources => GatewayOperation::ListResources,
            Self::Templates => GatewayOperation::ListResourceTemplates,
        }
    }

    const fn endpoint(self) -> &'static str {
        match self {
            Self::Prompts => "list_prompts",
            Self::Resources => "list_resources",
            Self::Templates => "list_resource_templates",
        }
    }
}

// the two prompt and resource requests whose operations the handler builds after the session checks
pub(super) enum Request<'a> {
    Prompt(&'a GetPromptRequestParams),
    Resource(&'a ReadResourceRequestParams),
}

// the session and proxy checks every prompt and resource handler runs before it builds an operation
fn checked_context<Operations>(
    server: &GatewayServer<Operations>,
    context: &RequestContext<RoleServer>,
) -> Result<OperationContext, ErrorData>
where
    Operations: OperationsPort,
{
    let version = session_version(&server.policy, context)?;
    ensure_not_proxy(server.context.proxy_mode)?;
    Ok(operation_context(&server.auth, &server.context, &version))
}

// the operation a prompt or resource request runs, built only after the checks pass
pub(super) fn prepare_operation<Operations>(
    server: &GatewayServer<Operations>,
    context: &RequestContext<RoleServer>,
    request: Request<'_>,
) -> Result<(OperationContext, GatewayOperation), ErrorData>
where
    Operations: OperationsPort,
{
    let operation_context = checked_context(server, context)?;
    let operation = match request {
        Request::Prompt(params) => GatewayOperation::GetPrompt(prompt_params(params)?),
        Request::Resource(params) => GatewayOperation::ReadResource(resource_url(&params.uri)?),
    };
    Ok((operation_context, operation))
}

// the execute step a prompt or resource handler shares once it has built its operation
pub(super) async fn execute<Operations>(
    operation: GatewayOperation,
    server: &GatewayServer<Operations>,
    context: &RequestContext<RoleServer>,
    operation_context: &OperationContext,
) -> Result<GatewayResult, GatewayError>
where
    Operations: OperationsPort,
{
    server
        .operations
        .execute(operation, operation_context, host_progress(context))
        .await
}

// a listing logs an operation failure and answers its empty page; the converter builds the page
pub(super) async fn list_with<Operations, Answer>(
    server: &GatewayServer<Operations>,
    context: &RequestContext<RoleServer>,
    listing: Listing,
    convert: fn(GatewayResult) -> Result<Answer, ErrorData>,
) -> Result<Answer, ErrorData>
where
    Operations: OperationsPort,
    Answer: Default,
{
    let operation_context = checked_context(server, context)?;
    match execute(listing.operation(), server, context, &operation_context).await {
        Ok(result) => convert(result),
        Err(error) => {
            tracing::error!("Error in {} endpoint: {error}", listing.endpoint());
            Ok(Answer::default())
        }
    }
}

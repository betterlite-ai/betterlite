use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use rmcp::RoleServer;
use rmcp::model::{ErrorData, GetPromptRequestParams, ReadResourceRequestParams};
use rmcp::service::RequestContext;

use super::super::{GatewayServer, OperationsPort};
use super::context::{ensure_not_proxy, operation_context, session_version};
use super::params::{prompt_params, resource_url};
use super::progress::host_progress;
use super::results::gateway_error;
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
pub(super) enum Request<'request> {
    Prompt(&'request GetPromptRequestParams),
    Resource(&'request ReadResourceRequestParams),
}

impl Request<'_> {
    fn operation(&self) -> Result<GatewayOperation, ErrorData> {
        match self {
            Self::Prompt(params) => Ok(GatewayOperation::GetPrompt(prompt_params(params)?)),
            Self::Resource(params) => {
                Ok(GatewayOperation::ReadResource(resource_url(&params.uri)?))
            }
        }
    }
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

pub(super) async fn execute<Operations>(
    server: &GatewayServer<Operations>,
    context: &RequestContext<RoleServer>,
    operation: GatewayOperation,
    operation_context: &OperationContext,
) -> Result<GatewayResult, GatewayError>
where
    Operations: OperationsPort,
{
    let progress = if matches!(operation, GatewayOperation::Discover) {
        None
    } else {
        host_progress(context)
    };
    // Upstream callbacks need the initiating peer even when the client sent no progress token.
    server
        .operations
        .execute(operation, operation_context, progress)
        .with_context(Context::current_with_value(context.clone()))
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
    match execute(server, context, listing.operation(), &operation_context).await {
        Ok(result) => convert(result),
        Err(error) => {
            tracing::error!("Error in {} endpoint: {error}", listing.endpoint());
            Ok(Answer::default())
        }
    }
}

// a prompt or resource request runs its operation after the checks
pub(super) async fn request_with<Operations>(
    server: &GatewayServer<Operations>,
    context: &RequestContext<RoleServer>,
    request: &Request<'_>,
) -> Result<GatewayResult, ErrorData>
where
    Operations: OperationsPort,
{
    let operation_context = checked_context(server, context)?;
    execute(server, context, request.operation()?, &operation_context)
        .await
        .map_err(|error| gateway_error(&error))
}

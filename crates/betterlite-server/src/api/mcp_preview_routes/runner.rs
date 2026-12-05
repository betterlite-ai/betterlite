use std::future::Future;

mod tests;
use std::sync::Arc;

use betterlite_mcp::client::cleanup::failure::Failure;
use betterlite_mcp::mcp_preview::prepare::PreparedPreview;
use betterlite_mcp::mcp_preview::timeouts::Timeouts;
use betterlite_mcp::mcp_preview::{
    Cancelled, ErrorResponse, Outcome, PreviewRequest, execute_with_mcp_client,
};
use serde::Serialize;
use uuid::Uuid;

use crate::mcp::preview_staging::client::{PreviewClient, list_tools_within};
use crate::mcp::preview_staging::openapi::ToolsResponse;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Connection,
    Tools,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Reply {
    Connected { status: &'static str },
    Tools(ToolsResponse),
    Error(ErrorResponse),
}

pub trait Runner: Send + Sync + 'static {
    fn run(
        &self,
        request: PreviewRequest,
        operation: Operation,
    ) -> impl Future<Output = Result<Outcome<Reply>, Cancelled>> + Send;
}

pub trait ClientFactory: Send + Sync + 'static {
    type Client: PreviewClient;
    fn create(
        &self,
        request: PreparedPreview,
    ) -> impl Future<Output = Result<Self::Client, Failure<<Self::Client as PreviewClient>::Error>>> + Send;
}

pub struct TemporaryRunner<Factory> {
    pub factory: Factory,
    pub timeouts: Timeouts,
}

impl<Factory> Runner for TemporaryRunner<Factory>
where
    Factory: ClientFactory,
{
    async fn run(
        &self,
        request: PreviewRequest,
        operation: Operation,
    ) -> Result<Outcome<Reply>, Cancelled> {
        execute_with_mcp_client(
            request,
            self.timeouts,
            Uuid::new_v4(),
            |prepared| self.factory.create(prepared),
            |mut client| async move {
                operate(&mut client, operation, self.timeouts)
                    .await
                    .map_err(|error| Failure::Error(Arc::new(error)))
            },
        )
        .await
    }
}

pub async fn operate<Client>(
    client: &mut Client,
    operation: Operation,
    timeouts: Timeouts,
) -> Result<Reply, Client::Error>
where
    Client: PreviewClient,
{
    if operation == Operation::Connection {
        client.connect().await?;
        return Ok(Reply::Connected { status: "ok" });
    }
    let deadline = client
        .timeout()
        .filter(|value| !value.is_zero())
        .unwrap_or(timeouts.client)
        .max(timeouts.listing);
    let Some(tools) = list_tools_within(client, deadline, timeouts.listing).await? else {
        let seconds = deadline.as_secs_f64();
        tracing::warn!(
            "MCP tools/list preview timed out after {seconds:?} seconds while paginating upstream tools"
        );
        return Ok(Reply::Error(ErrorResponse::from(format!(
            "Timed out listing tools after {seconds:?} seconds. The MCP server may be responding slowly or paginating excessively."
        ))));
    };
    Ok(Reply::Tools(ToolsResponse {
        tools,
        error: None,
        message: "Successfully retrieved tools".to_owned(),
    }))
}

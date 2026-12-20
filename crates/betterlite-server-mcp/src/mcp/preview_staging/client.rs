use std::error::Error;
use std::future::Future;
use std::time::Duration;

use betterlite_mcp::client::sessions::client::SessionClient;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::sessions::negotiate::ClientSession;
use betterlite_mcp::client::sessions::run::run_with_session;
use betterlite_mcp::client::sessions::runtime::{McpRuntime, SessionContext};
use betterlite_mcp::client::tools::listing::list_tools;
use betterlite_mcp::tools::pagination::McpSession;
use betterlite_mcp::tools::schemas::McpTool;
use tokio::time::timeout;

mod tests;

pub trait PreviewClient: Send {
    type Error: Error + Send + Sync + 'static;
    fn timeout(&self) -> Option<Duration>;
    fn connect(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn list_tools(
        &mut self,
        listing: Duration,
    ) -> impl Future<Output = Result<Vec<McpTool>, Self::Error>> + Send;
}

impl<Runtime> PreviewClient for SessionClient<Runtime>
where
    Runtime: McpRuntime,
    <Runtime::Session as SessionContext>::Session: McpSession<Error = SessionError<Runtime::Error>>,
    <<Runtime::Session as SessionContext>::Session as ClientSession>::InitializeResult: Send,
{
    type Error = SessionError<Runtime::Error>;
    fn timeout(&self) -> Option<Duration> {
        Some(self.auth.timeout)
    }
    async fn connect(&mut self) -> Result<(), Self::Error> {
        run_with_session(self, async |_session| Ok(()), false).await
    }
    async fn list_tools(&mut self, listing: Duration) -> Result<Vec<McpTool>, Self::Error> {
        list_tools(self, listing, true).await
    }
}

pub async fn list_tools_within<Client>(
    client: &mut Client,
    deadline: Duration,
    listing: Duration,
) -> Result<Option<Vec<McpTool>>, Client::Error>
where
    Client: PreviewClient,
{
    match timeout(deadline, client.list_tools(listing)).await {
        Ok(result) => result.map(Some),
        Err(_elapsed) => Ok(None),
    }
}

use betterlite_openai::completion_chat_bridge::reasoning::Capabilities;
use betterlite_provider::azure_dispatch::{self, Azure};
use betterlite_provider::operation::{ChatOperation, OperationError};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;

use crate::routes::completions::CompletionCalls;

pub(super) async fn prepared(
    calls: &CompletionCalls,
    chat: &ChatOperation,
    stream: bool,
    adapter: &Azure,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let live = calls.state.executor.model_cost.load();
    let flags = Capabilities::live(&live, &calls.catalog_keys);
    let input = azure_dispatch::chat_call(chat, deployment, stream, Some(flags))?;
    let composition = adapter.call_composition(&input).await?;
    let text = chat.request.text_headers.as_deref();
    azure_dispatch::prepared(&composition, input, text)
}

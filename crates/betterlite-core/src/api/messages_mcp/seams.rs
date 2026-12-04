use async_trait::async_trait;

use crate::api::messages_native_execute::entry::{MessagesEntryRequest, MessagesEntryResult};
use crate::api::messages_native_execute::error::MessagesExecuteError;

// litellm.anthropic_messages as the loop calls it: every round is one await and one typed result
#[async_trait]
pub trait MessagesMcpCalls: Send + Sync {
    async fn call(
        &self,
        request: MessagesEntryRequest,
    ) -> Result<MessagesEntryResult, MessagesExecuteError>;
}

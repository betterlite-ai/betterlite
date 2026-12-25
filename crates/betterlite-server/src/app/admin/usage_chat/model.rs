use std::future::{Future, ready};
use std::sync::Arc;

use futures_util::Stream;

use crate::app::inference::completion_target::{Client, CompletionError, SetupError};
use crate::routes::chat::streaming::ChatCalls;
use crate::usage_ai_chat::model::{ModelReply, ModelRequest, UsageChatModel};

use super::{stream, wire};

#[derive(Clone)]
pub(super) struct SdkUsageChatModel {
    pub(super) client: Result<Arc<Client>, Arc<SetupError>>,
}

impl UsageChatModel for SdkUsageChatModel {
    type Error = CompletionError;

    async fn complete(&self, request: &ModelRequest<'_>) -> Result<ModelReply, Self::Error> {
        let client = self.client.as_ref().map_err(Arc::clone)?;
        let args = wire::arguments(request, false)?;
        let calls = Arc::<ChatCalls>::clone(&client.calls);
        let outcome = Box::pin(client.invoke(request.model, args, calls)).await?;
        wire::reply(outcome)
    }

    fn stream(
        &self,
        request: &ModelRequest<'_>,
    ) -> impl Future<
        Output = Result<impl Stream<Item = Result<String, Self::Error>> + Send, Self::Error>,
    > + Send {
        ready(stream::open(self, request))
    }
}

use betterlite_interactions::types::response::InteractionsStreamChunk;
use futures_util::Stream;
use futures_util::stream;

use super::base::{ChunkTransform, InteractionsStreamBase};
use super::error::{AsyncStreamError, InteractionStreamError};
use super::logging::InteractionsStreamLogging;
use super::records::{
    HiddenParamsInput, InteractionsStreamSetup, InteractionsSuccessCall, hidden_params,
};
use super::response::{InteractionsAsyncResponse, InteractionsLineStream as _};

pub struct InteractionsStreamIterator<Response, Config, Logging>
where
    Response: InteractionsAsyncResponse,
    Config: ChunkTransform,
    Logging: InteractionsStreamLogging,
{
    pub lines: Response::Lines,
    pub base: InteractionsStreamBase<Config, Logging>,
}

impl<Response, Config, Logging> InteractionsStreamIterator<Response, Config, Logging>
where
    Response: InteractionsAsyncResponse,
    Config: ChunkTransform,
    Logging: InteractionsStreamLogging,
{
    pub fn new(
        response: Response,
        setup: InteractionsStreamSetup<'_, Config, Logging>,
    ) -> Result<Self, AsyncStreamError<Response, Config>> {
        let InteractionsStreamSetup {
            model,
            config,
            mut logging,
            litellm_metadata,
            custom_llm_provider,
            api_base,
        } = setup;
        let headers = response.headers();
        let hidden_params = hidden_params(HiddenParamsInput {
            headers: &headers,
            model,
            logging: &mut logging,
            metadata: litellm_metadata,
            api_base,
        })?;
        let start_time = logging.clock().now();
        let lines = response.aiter_lines();
        Ok(Self {
            lines,
            base: InteractionsStreamBase {
                model: model.map(str::to_owned),
                custom_llm_provider: custom_llm_provider.map(str::to_owned),
                config,
                logging,
                hidden_params,
                start_time,
                completed_response: None,
                finished: false,
            },
        })
    }

    pub async fn next_chunk(
        &mut self,
    ) -> Option<Result<InteractionsStreamChunk, AsyncStreamError<Response, Config>>> {
        loop {
            let line = match self.lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    self.base.finished = true;
                    return None;
                }
                Err(source) => {
                    self.base.finished = true;
                    return Some(Err(InteractionStreamError::Source { source }));
                }
            };
            let outcome = match self.base.process_chunk(&line) {
                Ok(outcome) => outcome,
                Err(source) => return Some(Err(InteractionStreamError::Transform { source })),
            };
            if outcome.completed {
                self.dispatch_completed();
            }
            if self.base.finished {
                return None;
            }
            if let Some(event) = outcome.event {
                return Some(Ok(event));
            }
        }
    }

    #[must_use]
    pub fn into_stream(
        self,
    ) -> impl Stream<Item = Result<InteractionsStreamChunk, AsyncStreamError<Response, Config>>>
    {
        stream::unfold(self, |mut iterator| async move {
            let item = iterator.next_chunk().await;
            item.map(|item| (item, iterator))
        })
    }

    fn dispatch_completed(&self) {
        let Some(response) = self.base.completed_response.clone() else {
            return;
        };
        let call = InteractionsSuccessCall {
            response,
            start_time: self.base.start_time,
            end_time: self.base.logging.clock().now(),
            cache_hit: None,
            prefer_async_handlers: true,
        };
        self.base.logging.dispatch_success_handlers(call);
    }
}

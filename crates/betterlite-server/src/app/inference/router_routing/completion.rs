use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterStream};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::failure::{class_failure, stream_failure};
use super::routed;
use crate::app::inference::google_sdk_call::converted;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;

// Router.acompletion over B9946's one RouterCompletion, with the caller's key its selection reads
pub struct CompletionCall {
    pub router: Arc<RouterCompletion>,
    pub caller: Option<UserAPIKeyAuth>,
    // a stream the client dropped closes on the server's tracker
    pub tasks: TaskTracker,
}

// Router.acompletion's answer as the steps answer it: a response leaves its hidden params, a stream reads one chunk object per item
pub(super) fn completion_outcome(
    answer: AsyncAnswer,
    tasks: &TaskTracker,
) -> Result<MessagesOutcome, MessagesCallError> {
    match answer {
        AsyncAnswer::Response(body) => routed(GenericOutcome::Json(*body)),
        AsyncAnswer::Stream(reader) => {
            let hidden =
                converted(reader.hidden_params()).map_err(|class| class_failure(&class))?;
            let open = OpenStream {
                reader: Some(reader),
                tasks: tasks.clone(),
            };
            Ok(MessagesOutcome::Stream {
                source: SharedSource {
                    items: chunk_items(open),
                    snapshot: None,
                    buffered: None,
                },
                hidden,
            })
        }
    }
}

// the router's stream until it ends; one that is dropped before its end still closes, so its deployment slot is released
pub(super) struct OpenStream {
    pub(super) reader: Option<Box<dyn RouterStream>>,
    pub(super) tasks: TaskTracker,
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        if let (Some(mut reader), Ok(runtime)) = (self.reader.take(), Handle::try_current()) {
            let closing = async move { reader.close().await };
            drop(self.tasks.spawn_on(closing, &runtime));
        }
    }
}

// each chunk as its JSON bytes; a failed read or encode ends the stream with its text
pub(super) fn chunk_items(open: OpenStream) -> ItemStream {
    stream::unfold(open, |mut current| async move {
        let reader = current.reader.as_mut()?;
        let read = reader.next_chunk().await.map_err(|error| error.to_string());
        let encoded = read.and_then(|chunk| {
            chunk
                .map(|body| serde_json::to_vec(&body).map_err(|error| error.to_string()))
                .transpose()
        });
        let failed = match encoded {
            Ok(Some(bytes)) => return Some((Ok(StreamItem::Bytes(Bytes::from(bytes))), current)),
            Ok(None) => None,
            Err(message) => Some(Err(stream_failure(message))),
        };
        if let Some(mut done) = current.reader.take() {
            done.close().await;
        }
        failed.map(|item| (item, current))
    })
    .boxed()
}

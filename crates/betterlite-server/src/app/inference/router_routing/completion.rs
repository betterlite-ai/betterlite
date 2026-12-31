use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::{envelope::WireField, error::class_message};
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError, RouterStream};
use futures_util::StreamExt as _;
use futures_util::stream;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::failure::{class_failure, stream_failure};
use super::{routed, take_hidden_params};
use crate::app::inference::google_sdk_call::converted;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{FailureParam, FailureType, ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

// Router.acompletion over B9946's one RouterCompletion, with the caller's key its selection reads
pub struct CompletionCall {
    pub router: Arc<RouterCompletion>,
    pub caller: Option<UserAPIKeyAuth>,
    // a stream the client dropped closes on the server's tracker
    pub tasks: TaskTracker,
}

// Router.acompletion's answer as the steps answer it: a response leaves its hidden params, a stream reads one chunk object per item
pub fn completion_outcome(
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

// Keep adopted fallback metadata separate from the body throughout the generator.
pub(super) fn chunk_items(open: OpenStream) -> ItemStream {
    stream::unfold(open, |mut current| async move {
        let reader = current.reader.as_mut()?;
        let failed = match reader.next_chunk().await {
            Ok(Some(Json::Object(mut body))) => {
                let hidden = take_hidden_params(&mut body);
                let chunk = StreamChunk {
                    body,
                    hidden,
                    kind: ChunkKind::ModelStream,
                };
                return Some((Ok(StreamItem::Chunk(chunk)), current));
            }
            Ok(Some(
                Json::Null | Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::List(_),
            )) => Some(stream_failure("expected a chat chunk".to_owned())),
            Ok(None) => None,
            Err(error) => Some(raised(&error)),
        };
        if let Some(mut done) = current.reader.take() {
            done.close().await;
        }
        failed.map(|failure| (Err(failure), current))
    })
    .boxed()
}

fn raised(error: &RouterError) -> StreamFailure {
    let details = error.class.metadata();
    StreamFailure {
        status_code: Some(details.status_code),
        error_type: match details.error_type {
            WireField::Missing(_) => FailureType::Missing,
            WireField::Null => FailureType::Null,
            WireField::Text(text) => FailureType::Text(text),
        },
        param: match details.param {
            WireField::Missing(_) => FailureParam::Missing,
            WireField::Null => FailureParam::Null,
            WireField::Text(text) => FailureParam::Text(text),
        },
        ..stream_failure(class_message(&error.class))
    }
}

use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterStream};
use futures_util::StreamExt as _;
use futures_util::stream;

use super::failure::{class_failure, router_stream_failure, stream_failure};
use super::{routed, take_hidden_params};
use crate::app::inference::google_sdk_call::converted;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

const NOT_AN_OBJECT: &str = "the router stream answered a chunk that is no JSON object";

// What Router.acompletion answered, in the shape the messages steps answer: a response takes the message shape and a stream the shared source
pub(crate) async fn router_answer(
    answer: AsyncAnswer,
) -> Result<MessagesOutcome, MessagesCallError> {
    match answer {
        AsyncAnswer::Response(body) => routed(GenericOutcome::Json(*body)),
        AsyncAnswer::Stream(mut source) => match converted(source.hidden_params()) {
            Ok(hidden) => Ok(MessagesOutcome::Stream {
                source: SharedSource {
                    items: chunk_items(source),
                    snapshot: None,
                    buffered: None,
                },
                hidden,
            }),
            // the stream holds its deployment until it is closed, so a stream the route cannot answer is closed here
            Err(class) => {
                source.close().await;
                Err(class_failure(&class))
            }
        },
    }
}

// The router stream's chunks as the generator's items; the stream closes once it ends or fails
fn chunk_items(source: Box<dyn RouterStream>) -> ItemStream {
    stream::unfold(Some(source), |state| async move {
        let mut current = state?;
        match next_item(current.as_mut()).await {
            Some(Ok(item)) => Some((Ok(item), Some(current))),
            Some(Err(failure)) => {
                current.close().await;
                Some((Err(failure), None))
            }
            None => {
                current.close().await;
                None
            }
        }
    })
    .boxed()
}

// One chunk object the generator restamps and frames, without its _hidden_params; a null chunk is an empty read, so the next one stands in
async fn next_item(source: &mut dyn RouterStream) -> Option<Result<StreamItem, StreamFailure>> {
    loop {
        match source.next_chunk().await {
            Ok(Some(Json::Object(mut body))) => {
                let hidden = take_hidden_params(&mut body);
                let chunk = StreamChunk {
                    body,
                    kind: ChunkKind::ModelStream,
                    hidden,
                };
                return Some(Ok(StreamItem::Chunk(chunk)));
            }
            Ok(Some(Json::Null)) => {}
            Ok(Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))) => {
                return Some(Err(stream_failure(NOT_AN_OBJECT.to_owned())));
            }
            Ok(None) => return None,
            Err(error) => return Some(Err(router_stream_failure(&error))),
        }
    }
}

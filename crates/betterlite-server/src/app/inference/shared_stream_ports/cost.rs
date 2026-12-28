use std::borrow::Cow;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_server_base::stream_chunks::{ChunkKind, StreamChunk, StreamItem};
use betterlite_tokenizer::count::Counter;
use bytes::Bytes;

use crate::passthrough_runtime::cost::recorder::{StreamCostPorts, server_stream_costs};
use crate::shared_stream::ports::CostInjection;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;
use crate::stream_usage_cost::StreamCostInjector;

// LiteLLM's _process_chunk_with_cost_injection over B8930's injector, built only when include_cost_in_streaming_usage is on
pub(crate) struct ProxyCostInjection {
    pub(crate) costs: StreamCostPorts,
}

// The request's tokenizer prices what the recorder counts; a request the server's counter layer never saw gets no injection
pub(crate) fn cost_injection(
    state: &ServerState,
    counter: Option<&Arc<Counter>>,
    ptu_cost_attribution: bool,
) -> Option<Arc<dyn CostInjection>> {
    if !state.config.sections.stream_usage_cost.enabled {
        return None;
    }
    let billing = Arc::new(TokenizerCounter {
        counter: Arc::clone(counter?),
    });
    let costs = server_stream_costs(state, billing, ptu_cost_attribution)?;
    Some(Arc::new(ProxyCostInjection { costs }))
}

impl CostInjection for ProxyCostInjection {
    // the route keeps no logging object for its stream, so every frame is priced by the model name alone
    fn inject(&self, item: StreamItem, model_name: &str) -> StreamItem {
        let injector = StreamCostInjector {
            enabled: true,
            recorder: self.costs.recorder.as_ref(),
            calculator: self.costs.calculator.as_ref(),
        };
        match item {
            StreamItem::Chunk(chunk) => {
                StreamItem::Chunk(priced_chunk(injector, chunk, model_name))
            }
            StreamItem::Bytes(bytes) => {
                let priced = match injector.process_bytes(&bytes, model_name, None) {
                    Cow::Owned(priced) => Some(Bytes::from(priced)),
                    Cow::Borrowed(_) => None,
                };
                StreamItem::Bytes(priced.unwrap_or(bytes))
            }
            StreamItem::Text(text) => {
                let priced = match injector.process_text(&text, model_name, None) {
                    Cow::Owned(priced) => Some(priced),
                    Cow::Borrowed(_) => None,
                };
                StreamItem::Text(priced.unwrap_or(text))
            }
        }
    }
}

// Only a dict is priced in LiteLLM; a ModelResponseStream, a full response or an event object passes as it came
fn priced_chunk(
    injector: StreamCostInjector<'_>,
    chunk: StreamChunk,
    model_name: &str,
) -> StreamChunk {
    if chunk.kind != ChunkKind::Plain {
        return chunk;
    }
    let object = Json::Object(chunk.body.clone());
    match injector.process_object(&object, model_name, None) {
        Cow::Owned(Json::Object(body)) => StreamChunk {
            body,
            kind: chunk.kind,
            hidden: chunk.hidden,
        },
        Cow::Owned(
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
        )
        | Cow::Borrowed(_) => chunk,
    }
}

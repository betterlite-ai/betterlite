use betterlite_a2a::provider_selector::{A2AProviderConfig, get_provider_config};
use betterlite_a2a::send::error::SendCallError;
use betterlite_proxy::agent_endpoints::a2a_stream::error::MessageError;
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{JsonStream, MessageStream, StreamOpen};
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde::de::value::MapDeserializer;

use super::bridge_wire::Submission;

pub struct BridgeMessages<S>(pub S);

#[derive(Deserialize)]
struct Route<'params> {
    custom_llm_provider: Option<&'params str>,
    model: Option<&'params str>,
}

// Only direct completions and LangFlow emit the bridge's own task. Other providers own their events.
fn bridge_history(open: &StreamOpen) -> bool {
    let Some(params) = &open.litellm_params else {
        return false;
    };
    let fields = params.iter().map(|(name, value)| (name.as_str(), value));
    // The underlying send reports invalid routing fields with the original field name.
    let Ok(route) = Route::deserialize(MapDeserializer::<_, serde_json::Error>::new(fields)) else {
        return false;
    };
    if route.custom_llm_provider.is_none_or(str::is_empty) {
        return false;
    }
    match get_provider_config(route.custom_llm_provider, route.model) {
        None | Some(A2AProviderConfig::LangFlow) => true,
        Some(
            A2AProviderConfig::PydanticAI
            | A2AProviderConfig::BedrockAgentCore
            | A2AProviderConfig::WatsonxOrchestrate,
        ) => false,
    }
}

impl<S> MessageStream for BridgeMessages<S>
where
    S: MessageStream,
{
    type Bridge = S::Bridge;

    fn messages(&self, open: StreamOpen) -> JsonStream<MessageError<Self::Bridge>> {
        let submitted = bridge_history(&open);
        let events = self.0.messages(open);
        if !submitted {
            return events;
        }
        // Only the initial task carries the SDK input dump. Later events use the bridge's output schema.
        events
            .enumerate()
            .map(|(index, event)| {
                if index != 0 {
                    return event;
                }
                serde_json::from_value::<Submission>(event?)
                    .and_then(serde_json::to_value)
                    .map_err(|source| {
                        MessageError::Agent(Box::new(SendCallError::Json {
                            value: "completion bridge task",
                            source,
                        }))
                    })
            })
            .boxed()
    }
}

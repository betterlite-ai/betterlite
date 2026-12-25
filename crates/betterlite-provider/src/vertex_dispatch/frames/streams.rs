#[rustfmt::skip] use betterlite_core::message_utilities::response_streams::iterators::ModelResponseIterator;
#[rustfmt::skip] use betterlite_models::decisions::Json;
#[rustfmt::skip] use betterlite_openai::chat::deployment::vertex::{VertexFrameFailure, VertexFrameStream};
#[rustfmt::skip] use betterlite_openai::stream::chunk::{Choice, Chunk, Delta};
#[rustfmt::skip] use futures_util::{Stream, StreamExt as _, stream};
#[rustfmt::skip] use jiff::Timestamp;
#[rustfmt::skip] use uuid::Uuid;

#[rustfmt::skip] use crate::adapters::vertex_agent_stream::VertexAgentStream;
#[rustfmt::skip] use crate::vertex_dispatch::execution::stream_failure;

#[rustfmt::skip] use super::{OBJECT, encode};

#[rustfmt::skip] const ASSISTANT: &str = "assistant";
#[rustfmt::skip] const STOP: &str = "stop";
#[rustfmt::skip] type Frame = Result<Vec<u8>, VertexFrameFailure>;

// LiteLLM's agent iterator answers each parsed chunk with that chunk, and a read failure ends the wrapper.
#[rustfmt::skip] pub(crate) fn agent(source: VertexAgentStream) -> VertexFrameStream {
    Box::pin(stream::unfold(source, |mut current| async move {
        match current.next_chunk().await {
            Ok(Some(chunk)) => Some((encode(&chunk), current)),
            Ok(None) => None,
            Err(error) => Some((Err(stream_failure(error)), current)),
        }
    }))
}

// CustomStreamWrapper names the assistant on the first non-empty chunk and finishes a legacy stream with stop.
#[rustfmt::skip] pub(crate) fn legacy<S>(source: S, model: &str) -> VertexFrameStream
where S: Stream<Item = Result<String, VertexFrameFailure>> + Send + Unpin + 'static {
    Box::pin(stream::unfold(
        TextState { source, identity: TextIdentity::new(model), started: false, done: false },
        |mut state| async move { state.next_frame().await.map(|frame| (frame, state)) },
    ))
}

#[rustfmt::skip] struct TextIdentity { id: String, model: String, created: u64 }

#[rustfmt::skip] impl TextIdentity {
    fn new(model: &str) -> Self {
        Self {
            id: format!("chatcmpl-{}", Uuid::new_v4()),
            model: model.to_owned(),
            created: u64::try_from(Timestamp::now().as_second()).unwrap_or(0),
        }
    }
}

#[rustfmt::skip] struct TextState<S> { source: S, identity: TextIdentity, started: bool, done: bool }

#[rustfmt::skip] impl<S> TextState<S>
where S: Stream<Item = Result<String, VertexFrameFailure>> + Unpin {
    // a chunk whose text is empty is not non-empty for LiteLLM, so its wrapper drops it
    async fn next_frame(&mut self) -> Option<Frame> {
        if self.done { return None; }
        loop {
            match self.source.next().await {
                Some(Ok(text)) if text.is_empty() => {}
                Some(Ok(text)) => { let role = (!self.started).then_some(ASSISTANT); self.started = true; return Some(text_frame(&self.identity, role, Some(&text), None)); }
                Some(Err(error)) => { self.done = true; return Some(Err(error)); }
                None => { self.done = true; return Some(text_frame(&self.identity, None, None, Some(STOP))); }
            }
        }
    }
}

// LiteLLM sends the whole response's repr as the content (not ported, docs/compatibility.md); betterlite reads choices[0].message.content.
#[rustfmt::skip] pub(crate) fn fake(mut source: ModelResponseIterator, model: &str) -> VertexFrameStream {
    let Some(response) = Iterator::next(&mut source) else { return Box::pin(stream::empty::<Frame>()); };
    let identity = TextIdentity::new(model);
    let mut frames = Vec::new();
    if let Some(text) = fake_content(&response).filter(|text| !text.is_empty()) {
        frames.push(text_frame(&identity, Some(ASSISTANT), Some(text), None));
    }
    frames.push(text_frame(&identity, None, None, Some(STOP)));
    Box::pin(stream::iter(frames))
}

#[rustfmt::skip] fn fake_content(response: &Json) -> Option<&str> {
    let Json::Object(fields) = response else { return None; };
    let Some(Json::List(choices)) = fields.get("choices") else { return None; };
    let Some(Json::Object(choice)) = choices.first() else { return None; };
    let Some(Json::Object(message)) = choice.get("message") else { return None; };
    let Some(Json::Text(content)) = message.get("content") else { return None; };
    Some(content.as_str())
}

#[rustfmt::skip] fn text_frame(identity: &TextIdentity, role: Option<&str>, content: Option<&str>, finish: Option<&str>) -> Frame {
    let delta = Delta { role: role.map(str::to_owned), content: content.map(str::to_owned), refusal: None, tool_calls: None, function_call: None, reasoning_content: None, thinking_blocks: None };
    let choice = Choice { index: 0, delta, finish_reason: finish.map(str::to_owned), logprobs: None };
    encode(&Chunk { id: identity.id.clone(), object: OBJECT.to_owned(), created: identity.created, model: identity.model.clone(), choices: vec![choice], usage: None, system_fingerprint: None, service_tier: None })
}

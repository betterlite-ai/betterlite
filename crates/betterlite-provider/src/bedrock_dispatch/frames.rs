use super::gateway::{Prepared, rejected, unavailable};
use super::runtime::Sources;
use crate::{operation::OperationError, prepared::body::convert};
use betterlite_anthropic::stream_decode::{decode_anthropic_event, error::DecodeError};
use betterlite_bedrock::{
    agentcore_response::reply::decode_agentcore_reply,
    agentcore_stream::{
        AgentCoreStream, AgentCoreStreamError, PROVIDER,
        transport::{Chunks, StreamHead},
    },
    aws_endpoints::provider::{BedrockInvokeProvider, invoke_provider},
    bedrock_http_stream::{
        StreamDeps,
        stream::{ChunkStream, FramedCall, StreamFailure, framed},
    },
    claude_platform::stream::{StreamFlags, get_model_response_iterator},
    converse_events::ChunkProjection,
    invoke_events::{DecoderClock, InvokeChunk, fake::FakeStream},
    openai_invoke::stream::{ResponseStream, StreamInput},
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::error::HttpError;
use betterlite_openai::{
    chat_choices::stream::{StreamError, chunk_parser},
    stream::{SseError, SseParser},
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::engine::error::EngineError;
use futures_util::{
    StreamExt as _, TryStreamExt as _,
    stream::{self, BoxStream},
};
use http::header::CONTENT_TYPE;
use serde::Serialize;
use std::{
    collections::VecDeque, convert::Infallible, future::ready, mem::discriminant, sync::Arc,
};

const DONE: &[u8] = b"data: [DONE]\n\n";

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error(transparent)]
    Transport(#[from] HttpError),
    #[error(transparent)]
    Event(#[from] StreamFailure),
    #[error(transparent)]
    Agent(#[from] AgentCoreStreamError),
    #[error(transparent)]
    Claude(#[from] DecodeError<Infallible, EngineError>),
    #[error(transparent)]
    Sse(#[from] SseError),
    #[error(transparent)]
    Chunk(#[from] StreamError),
    #[error("invalid stream JSON")]
    Decode(#[source] serde_json::Error),
    #[error("failed to encode chat chunk")]
    Encode(#[source] serde_json::Error),
}

type Frames = BoxStream<'static, Result<Vec<u8>, Failure>>;

// After the response head has been sent, provider errors travel as error events.
#[rustfmt::skip]
fn relay(frames:Frames)->Chunks{
    frames.map(|result|match result{
        Ok(bytes)=>Ok(bytes),
        Err(Failure::Transport(error)|Failure::Event(StreamFailure::Read(error))|Failure::Agent(AgentCoreStreamError::Body(error)))=>Err(error),
        Err(error)=>Ok(failure_event(&error)),
    }).boxed()
}
#[rustfmt::skip]
fn failure_event(error:&Failure)->Vec<u8>{
    let status=match error{
        Failure::Chunk(StreamError::Provider{status,..})|Failure::Agent(AgentCoreStreamError::Provider{status,..})=>*status,
        Failure::Event(source)=>source.status().unwrap_or(502),
        Failure::Encode(_)=>500,
        Failure::Sse(_)|Failure::Chunk(_)|Failure::Claude(_)|Failure::Agent(_)|Failure::Transport(_)|Failure::Decode(_)=>502,
    };
    tracing::warn!(status,kind=?discriminant(error),"Bedrock stream failed");
    format!("data: {{\"error\":{{\"message\":\"Bedrock stream failed\",\"code\":{status}}}}}\n\n").into_bytes()
}
fn events(chunks: Chunks) -> Frames {
    async_stream::stream! {
        let mut parser=SseParser::default();
        let mut source=chunks.map(Some).chain(stream::once(ready(None)));
        while let Some(item)=source.next().await{
            let batch=match item{
                Some(Ok(chunk))=>match parser.push(&chunk){
                    Ok(batch)=>batch,
                    Err(error)=>{yield Err(Failure::Sse(error));return;}
                },
                Some(Err(error))=>{yield Err(Failure::Transport(error));return;},
                None=>parser.finish(),
            };
            for event in batch{
                if event==b"[DONE]"{return;}
                yield Ok(event);
            }
        }
    }
    .boxed()
}

pub(super) fn reasoning(chunks: Chunks, clock: DecoderClock) -> Chunks {
    relay(async_stream::stream!{
        let response=ResponseStream::from(StreamInput{stream:events(chunks),sync_stream:false,json_mode:None});
        let mut handler=response.handler;
        let mut input=response.input.stream;
        while let Some(item)=input.next().await{
            let payload=match item{Ok(bytes)=>bytes,Err(error)=>{yield Err(error);return;}};
            let raw=match serde_json::from_slice(&payload){Ok(raw)=>raw,Err(error)=>{yield Err(Failure::Decode(error));return;}};
            let mut chunk=match chunk_parser(&raw,clock.next_id,clock.now){Ok(chunk)=>chunk,Err(error)=>{yield Err(Failure::Chunk(error));return;}};
            handler.chunk_parser(&mut chunk);
            match encode(&chunk){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
        }
        yield Ok(DONE.to_vec());
    }.boxed())
}

#[rustfmt::skip]
pub(super) fn stream(inner:&Prepared,head:StreamHead)->Result<Chunks,OperationError>{
    let call=&inner.completion;
    let shared=Arc::clone(&inner.shared);
    let sources=shared.bedrock.as_ref().ok_or_else(unavailable)?.sources;
    if call.target.is_none(){return Ok(head.chunks);}
    let binary=head.headers.get(CONTENT_TYPE).is_some_and(|content|content=="application/vnd.amazon.eventstream");
    if call.tag==Tag::RuntimeChatCompletions || (call.tag==Tag::OpenAi && !binary){
        return Ok(reasoning(head.chunks,sources.clock));
    }
    let model=call.model.clone();
    if call.tag==Tag::AgentCore{
        return Ok(agent(head,model,sources,shared.max_event_bytes));
    }
    let json_mode=call.optional.get("json_mode").map(convert).transpose()?;
    if matches!(call.tag,Tag::ClaudePlatform|Tag::Mantle){
        let flags=StreamFlags{sync_stream:false,json_mode};
        let counter=CollectedCounter{engine:shared.engine.clone()};
        let mut iterator=get_model_response_iterator(events(head.chunks),flags,counter,&sources,shared.max_event_bytes);
        return Ok(relay(async_stream::stream!{
            while let Some(item)=iterator.source.next().await{
                let payload=match item{Ok(bytes)=>bytes,Err(error)=>{yield Err(error);return;}};
                let decoded=match decode_anthropic_event(&mut iterator.converter,&payload,iterator.max_event_bytes,&mut iterator.accumulated_bytes){
                    Ok(decoded)=>decoded,
                    Err(error)=>{yield Err(Failure::Claude(error));return;}
                };
                if let Some(chunk)=decoded{
                    match encode(&chunk){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
                }
            }
            yield Ok(DONE.to_vec());
        }.boxed()));
    }
    invoke(inner,head,json_mode)
}

#[rustfmt::skip]
fn invoke(inner:&Prepared,head:StreamHead,json_mode:Option<bool>)->Result<Chunks,OperationError>{
    let call=&inner.completion;
    let shared=Arc::clone(&inner.shared);
    let sources=shared.bedrock.as_ref().ok_or_else(unavailable)?.sources;
    let model=call.model.clone();
    let provider=if call.tag==Tag::Converse{None}else{invoke_provider(&model).map(BedrockInvokeProvider::name)};
    let client=shared.bedrock.as_ref().ok_or_else(unavailable)?.remote.client.clone();
    Ok(relay(async_stream::stream!{
        let request=FramedCall{model:&model,json_mode,provider,sync:false};
        let deps=StreamDeps{supplied:None,default:Arc::new(client.clone()),ids:Arc::new(sources),clock:sources.clock,redactor:&shared.redactor,timeout:client.limits.read_timeout,now:(sources.now)()};
        let mut chunks=framed(&request,&deps,head).chunks;
        let id=format!("chatcmpl-{}",(sources.clock.next_id)());
        while let Some(item)=chunks.next().await{
            let chunk=match item{Ok(chunk)=>chunk,Err(error)=>{yield Err(Failure::Event(error));return;}};
            match project(chunk,&model,&id,sources.clock){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
        }
        yield Ok(DONE.to_vec());
    }.boxed()))
}

pub(super) fn fake(inner: &Prepared, body: &[u8]) -> Result<Chunks, OperationError> {
    let runtime = inner.shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let clock = runtime.sources.clock;
    let model = inner.completion.model.clone();
    let response = serde_json::from_slice(body).map_err(rejected)?;
    Ok(relay(
        async_stream::stream! {
            let mut chunks=ChunkStream::Fake(FakeStream{response,json_mode:None,is_done:false});
            let id=format!("chatcmpl-{}",(clock.next_id)());
            while let Some(item) = chunks.next().await {
                let chunk=match item{Ok(chunk)=>chunk,Err(error)=>{yield Err(Failure::Event(error));return;}};
                match project(chunk, &model, &id, clock){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
            }
            yield Ok(DONE.to_vec());
        }
        .boxed(),
    ))
}

#[derive(Serialize)]
struct Frame<'frame, D, U> {
    id: &'frame str,
    model: &'frame str,
    created: i64,
    object: &'static str,
    choices: [Choice<D>; 1],
    usage: Option<U>,
}
#[derive(Serialize)]
struct Choice<D> {
    delta: D,
    index: i64,
    finish_reason: Option<String>,
}
#[derive(Serialize)]
struct Delta<T, P> {
    content: String,
    tool_calls: Option<[T; 1]>,
    provider_specific_fields: Option<P>,
}

#[rustfmt::skip]
fn project(chunk:InvokeChunk,model:&str,id:&str,clock:DecoderClock)->Result<Vec<u8>,Failure>{
    let created=(clock.now)();
    let object="chat.completion.chunk";
    match chunk{
        InvokeChunk::Anthropic(event)=>encode(&event),
        InvokeChunk::DeepSeek(reply)|InvokeChunk::OpenAiCompatible(reply)=>encode(&reply),
        InvokeChunk::Base(projection)=>match *projection{
            ChunkProjection::Converse(answer)=>{
                let choice=Choice{delta:answer.delta,index:answer.index,finish_reason:answer.finish_reason};
                encode(&Frame{id:&answer.id,model:&answer.model,created,object,choices:[choice],usage:answer.usage})
            }
            ChunkProjection::Generic(answer)=>{
                let delta=Delta{content:answer.text,tool_calls:answer.tool_use.map(|tool|[tool]),provider_specific_fields:answer.provider_specific_fields};
                let choice=Choice{delta,index:answer.index.unwrap_or_default(),finish_reason:answer.is_finished.then_some(answer.finish_reason)};
                encode(&Frame{id,model,created,object,choices:[choice],usage:answer.usage})
            }
        }
    }
}

fn encode<T>(chunk: &T) -> Result<Vec<u8>, Failure>
where
    T: Serialize,
{
    let mut bytes = b"data: ".to_vec();
    serde_json::to_writer(&mut bytes, chunk).map_err(Failure::Encode)?;
    bytes.extend_from_slice(b"\n\n");
    Ok(bytes)
}

fn agent(head: StreamHead, model: String, sources: Sources, limit: usize) -> Chunks {
    relay(async_stream::stream!{
            let mut decoder=if head.headers.get(CONTENT_TYPE).is_some_and(|content|content.as_bytes().starts_with(b"application/json")){
                let data=match head.chunks.try_fold(Vec::new(),|mut data,part|{
                    if data.len().saturating_add(part.len())>limit{return ready(Err(HttpError::TooLarge{limit}));}
                    data.extend(part);
                    ready(Ok(data))
                }).await{Ok(data)=>data,Err(error)=>{yield Err(Failure::Transport(error));return;}};
                let answer=match decode_agentcore_reply(&data,Some("application/json")).map_err(AgentCoreStreamError::Reply){Ok(answer)=>answer,Err(error)=>{yield Err(Failure::Agent(error));return;}};
                AgentCoreStream::ready(&model,Arc::new(sources),&answer.content)
            }else{
                AgentCoreStream{provider:PROVIDER,model,ids:Arc::new(sources),chunks:Some(head.chunks),buffer:Vec::new(),pending:VecDeque::new(),failure:None}
            };
            loop{
                let item=match decoder.next_chunk().await{Ok(Some(item))=>item,Ok(None)=>break,Err(error)=>{yield Err(Failure::Agent(error));return;}};
                match encode(&item){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
            }
            yield Ok(DONE.to_vec());
        }.boxed())
}

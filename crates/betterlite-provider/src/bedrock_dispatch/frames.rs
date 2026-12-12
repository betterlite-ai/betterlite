use super::gateway::{Prepared, openai_error_type, rejected, unavailable};
use super::runtime::Sources;
use crate::operation::OperationError;
use betterlite_anthropic::stream_decode::{decode_anthropic_event, error::DecodeError};
use betterlite_anthropic::stream_events::chunk::StreamEventChunk;
use betterlite_bedrock::{
    agentcore_stream::{
        AgentCoreStreamError,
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
    reasoning_stream::stream::StreamingHandler,
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::error::HttpError;
use betterlite_openai::{
    chat_choices::stream::{StreamError, chunk_parser},
    chat_choices::wire::StreamReply,
    stream::{SseError, SseParser},
};
use betterlite_prompts::bedrock_tools::name::ToolNameMap;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::engine::error::EngineError;
use futures_util::{
    StreamExt as _,
    stream::{self, BoxStream},
};
use http::header::CONTENT_TYPE;
use serde::Serialize;
use std::{
    convert::Infallible,
    future::ready,
    mem::discriminant,
    sync::{Arc, PoisonError},
};

mod agent;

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

// A frame that cannot be written, a decode failure or a provider error after the head ends the stream with LiteLLM's
// sanitized error event; only a failed body read aborts it.
#[rustfmt::skip]
fn relay(frames:Frames)->Chunks{
    frames.map(|result|match result{
        Ok(bytes)=>Ok(bytes),
        Err(Failure::Transport(error)|Failure::Event(StreamFailure::Read(error))|Failure::Agent(AgentCoreStreamError::Body(error)))=>Err(error),
        Err(error)=>Ok(failure_event(&error)),
    }).boxed()
}

// async_data_generator's except branch: str(e), the status-derived type, a null param and the status as the code.
#[rustfmt::skip]
fn failure_event(error:&Failure)->Vec<u8>{
    let (status,message)=match error{
        Failure::Chunk(StreamError::Provider{message,status})=>(*status,message.clone()),
        Failure::Agent(AgentCoreStreamError::Provider{status,cause})=>(*status,cause.to_string()),
        Failure::Event(source)=>(source.status().unwrap_or(500),source.to_string()),
        Failure::Sse(_)|Failure::Chunk(_)|Failure::Claude(_)|Failure::Agent(_)|Failure::Decode(_)|Failure::Encode(_)|Failure::Transport(_)=>(500,error.to_string()),
    };
    tracing::warn!(status,kind=?discriminant(error),"Bedrock stream failed");
    let event=serde_json::json!({"error":{"message":message,"type":openai_error_type(status),"param":null,"code":status}});
    let mut bytes=b"data: ".to_vec();
    if serde_json::to_writer(&mut bytes,&event).is_err(){return Vec::new();}
    bytes.extend_from_slice(b"\n\n");
    bytes
}

#[rustfmt::skip]
fn events(chunks:Chunks)->Frames{
    async_stream::stream!{
        let mut parser=SseParser::default();
        let mut source=chunks.map(Some).chain(stream::once(ready(None)));
        while let Some(item)=source.next().await{
            let batch=match item{
                Some(Ok(chunk))=>match parser.push(&chunk){Ok(batch)=>batch,Err(error)=>{yield Err(Failure::Sse(error));return;}},
                Some(Err(error))=>{yield Err(Failure::Transport(error));return;},
                None=>parser.finish(),
            };
            for event in batch{
                if event==b"[DONE]"{return;}
                yield Ok(event);
            }
        }
    }.boxed()
}

#[rustfmt::skip]
pub(super) fn stream(inner:&Prepared,head:StreamHead)->Result<Chunks,OperationError>{
    let call=&inner.completion;
    let shared=Arc::clone(&inner.shared);
    let sources=shared.bedrock.as_ref().ok_or_else(unavailable)?.sources;
    let binary=head.headers.get(CONTENT_TYPE).is_some_and(|content|content=="application/vnd.amazon.eventstream");
    // execute() carried the plan and the effective json mode for the converters that run after it returned.
    let carried=inner.carried.lock().unwrap_or_else(PoisonError::into_inner);
    let json_mode=carried.json_mode;
    let mappings=carried.plan.as_ref().map(|plan|plan.tool_name_mappings.clone()).unwrap_or_default();
    drop(carried);
    // The separate bedrock_mantle branch builds an OpenAI body, so its SSE is the OpenAI handler's, not a raw relay.
    if call.target.is_none(){return openai(inner,head,false);}
    if call.tag==Tag::RuntimeChatCompletions{return openai(inner,head,true);}
    if call.tag==Tag::OpenAi&&!binary{return openai(inner,head,false);}
    if call.tag==Tag::AgentCore{return Ok(agent::stream(head,call.model.clone(),sources,shared.max_event_bytes));}
    if matches!(call.tag,Tag::ClaudePlatform|Tag::Mantle){return claude(inner,head,json_mode);}
    invoke(inner,head,json_mode,mappings)
}

// The OpenAI-like handler: chunk_parser builds the id, object, created and finish reason, and the request model fills a
// model the provider omitted. Only runtime chat runs B620's reasoning splitter.
#[rustfmt::skip]
fn openai(inner:&Prepared,head:StreamHead,split:bool)->Result<Chunks,OperationError>{
    let sources=inner.shared.bedrock.as_ref().ok_or_else(unavailable)?.sources;
    Ok(reasoning(head.chunks,inner.completion.model.clone(),sources.clock,split))
}
#[rustfmt::skip]
pub(super) fn reasoning(chunks:Chunks,model:String,clock:DecoderClock,split:bool)->Chunks{
    relay(async_stream::stream!{
        let mut handler=StreamingHandler::default();
        let mut done=false;
        let mut source=events(chunks);
        while let Some(item)=source.next().await{
            let payload=match item{Ok(bytes)=>bytes,Err(error)=>{yield Err(error);return;}};
            let raw=match serde_json::from_slice(&payload){Ok(raw)=>raw,Err(error)=>{yield Err(Failure::Decode(error));return;}};
            let mut chunk=match chunk_parser(&raw,clock.next_id,clock.now){Ok(chunk)=>chunk,Err(error)=>{yield Err(Failure::Chunk(error));return;}};
            if split{handler.chunk_parser(&mut chunk);}
            if chunk.model.is_none(){chunk.model=Some(model.clone());}
            done|=chunk.choices.iter().any(|choice|choice.finish_reason.is_some());
            match encode(&chunk){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
        }
        if !done{match closing(&model,clock){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}}
        yield Ok(DONE.to_vec());
    }.boxed())
}

#[rustfmt::skip]
fn claude(inner:&Prepared,head:StreamHead,json_mode:Option<bool>)->Result<Chunks,OperationError>{
    let shared=Arc::clone(&inner.shared);
    let runtime=shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let sources=runtime.sources;
    let model=inner.completion.model.clone();
    let flags=StreamFlags{sync_stream:false,json_mode};
    let counter=CollectedCounter{engine:shared.engine.clone()};
    let mut iterator=get_model_response_iterator(events(head.chunks),flags,counter,&sources,shared.max_event_bytes);
    Ok(relay(async_stream::stream!{
        let mut done=false;
        while let Some(item)=iterator.source.next().await{
            let payload=match item{Ok(bytes)=>bytes,Err(error)=>{yield Err(error);return;}};
            let decoded=match decode_anthropic_event(&mut iterator.converter,&payload,iterator.max_event_bytes,&mut iterator.accumulated_bytes){
                Ok(decoded)=>decoded,
                Err(error)=>{yield Err(Failure::Claude(error));return;}
            };
            let Some(event)=decoded else{continue;};
            let reply=match event_reply(&event,&model,sources.clock){Ok(reply)=>reply,Err(error)=>{yield Err(error);return;}};
            done|=reply.choices.iter().any(|choice|choice.finish_reason.is_some());
            match encode(&reply){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}
        }
        if !done{match closing(&model,sources.clock){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}}
        yield Ok(DONE.to_vec());
    }.boxed()))
}

#[rustfmt::skip]
fn invoke(inner:&Prepared,head:StreamHead,json_mode:Option<bool>,mappings:ToolNameMap)->Result<Chunks,OperationError>{
    let call=&inner.completion;
    let shared=Arc::clone(&inner.shared);
    let runtime=shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let sources=runtime.sources;
    let model=call.model.clone();
    let provider=if call.tag==Tag::Converse{None}else{invoke_provider(&model).map(BedrockInvokeProvider::name)};
    let client=runtime.remote.client.clone();
    Ok(relay(async_stream::stream!{
        let request=FramedCall{model:&model,json_mode,provider,sync:false};
        let deps=StreamDeps{supplied:None,default:Arc::new(client.clone()),ids:Arc::new(sources),clock:sources.clock,redactor:&shared.redactor,timeout:client.limits.read_timeout,now:(sources.now)()};
        let mut chunks=framed(&request,&deps,head).with_mappings(mappings).chunks;
        let id=format!("chatcmpl-{}",(sources.clock.next_id)());
        let mut done=false;
        while let Some(item)=chunks.next().await{
            let chunk=match item{Ok(chunk)=>chunk,Err(error)=>{yield Err(Failure::Event(error));return;}};
            let (bytes,finished)=match project(chunk,&model,&id,sources.clock){Ok(step)=>step,Err(error)=>{yield Err(error);return;}};
            done|=finished;
            yield Ok(bytes);
        }
        if !done{match closing(&model,sources.clock){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}}
        yield Ok(DONE.to_vec());
    }.boxed()))
}

#[rustfmt::skip]
pub(super) fn fake(inner:&Prepared,body:&[u8])->Result<Chunks,OperationError>{
    let runtime=inner.shared.bedrock.as_ref().ok_or_else(unavailable)?;
    let clock=runtime.sources.clock;
    let model=inner.completion.model.clone();
    let json_mode=inner.carried.lock().unwrap_or_else(PoisonError::into_inner).json_mode;
    let response=serde_json::from_slice(body).map_err(rejected)?;
    Ok(relay(async_stream::stream!{
        let mut chunks=ChunkStream::Fake(FakeStream{response,json_mode,is_done:false});
        let id=format!("chatcmpl-{}",(clock.next_id)());
        let mut done=false;
        while let Some(item)=chunks.next().await{
            let chunk=match item{Ok(chunk)=>chunk,Err(error)=>{yield Err(Failure::Event(error));return;}};
            let (bytes,finished)=match project(chunk,&model,&id,clock){Ok(step)=>step,Err(error)=>{yield Err(error);return;}};
            done|=finished;
            yield Ok(bytes);
        }
        if !done{match closing(&model,clock){Ok(bytes)=>{yield Ok(bytes);} Err(error)=>{yield Err(error);return;}}}
        yield Ok(DONE.to_vec());
    }.boxed()))
}

#[rustfmt::skip]
fn event_reply(event:&StreamEventChunk,model:&str,clock:DecoderClock)->Result<StreamReply,Failure>{
    let raw=serde_json::to_value(event).map_err(Failure::Decode)?;
    let mut reply=chunk_parser(&raw,clock.next_id,clock.now).map_err(Failure::Chunk)?;
    if reply.model.is_none(){reply.model=Some(model.to_owned());}
    Ok(reply)
}

#[rustfmt::skip]
fn project(chunk:InvokeChunk,model:&str,id:&str,clock:DecoderClock)->Result<(Vec<u8>,bool),Failure>{
    let created=(clock.now)();
    let object="chat.completion.chunk";
    match chunk{
        InvokeChunk::Anthropic(event)=>{
            let reply=event_reply(&event,model,clock)?;
            let done=reply.choices.iter().any(|choice|choice.finish_reason.is_some());
            Ok((encode(&reply)?,done))
        }
        InvokeChunk::DeepSeek(mut reply)|InvokeChunk::OpenAiCompatible(mut reply)=>{
            if reply.model.is_none(){reply.model=Some(model.to_owned());}
            let done=reply.choices.iter().any(|choice|choice.finish_reason.is_some());
            Ok((encode(&reply)?,done))
        }
        InvokeChunk::Base(projection)=>match *projection{
            ChunkProjection::Converse(answer)=>{
                let done=answer.finish_reason.is_some();
                let frame=serde_json::json!({"id":&answer.id,"model":&answer.model,"created":created,"object":object,"choices":[{"delta":answer.delta,"index":answer.index,"finish_reason":answer.finish_reason}],"usage":answer.usage});
                Ok((encode(&frame)?,done))
            }
            ChunkProjection::Generic(answer)=>{
                let delta=serde_json::json!({"content":answer.text,"tool_calls":answer.tool_use.map(|tool|[tool]),"provider_specific_fields":answer.provider_specific_fields});
                let choice=serde_json::json!({"delta":delta,"index":answer.index.unwrap_or_default(),"finish_reason":answer.is_finished.then_some(answer.finish_reason)});
                let frame=serde_json::json!({"id":id,"model":model,"created":created,"object":object,"choices":[choice],"usage":answer.usage});
                Ok((encode(&frame)?,answer.is_finished))
            }
        }
    }
}

// CustomStreamWrapper's finish_reason_handler: a stream that ended without one still gets this closing chunk.
#[rustfmt::skip]
fn closing(model:&str,clock:DecoderClock)->Result<Vec<u8>,Failure>{
    let raw=serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
    let mut chunk=chunk_parser(&raw,clock.next_id,clock.now).map_err(Failure::Chunk)?;
    if chunk.model.is_none(){chunk.model=Some(model.to_owned());}
    encode(&chunk)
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

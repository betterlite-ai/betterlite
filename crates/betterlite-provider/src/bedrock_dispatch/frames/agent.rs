use super::{
    DONE, InputError, encode,
    failure::{Failure, relay},
};
use crate::bedrock_dispatch::{Frames, runtime::Sources};
use betterlite_bedrock::{
    agentcore_response::reply::decode_agentcore_reply,
    agentcore_stream::{AgentCoreStream, AgentCoreStreamError, PROVIDER, transport::StreamHead},
};
use betterlite_http::error::HttpError;
use futures_util::{StreamExt as _, TryStreamExt as _, future::ready};
use http::header::CONTENT_TYPE;
use std::collections::VecDeque;
use std::sync::Arc;

// AgentCore answers either one JSON body or its own event stream; both become the same chunk frames.
pub(super) fn stream(head: StreamHead, model: String, sources: Sources, limit: usize) -> Frames {
    let requested = model.clone();
    relay(async_stream::stream!{
            let mut decoder=if head.headers.get(CONTENT_TYPE).is_some_and(|content|content.as_bytes().starts_with(b"application/json")){
                let data=match head.chunks.try_fold(Vec::new(),|mut data,part|{
                    if data.len().saturating_add(part.len())>limit{return ready(Err(HttpError::TooLarge{limit}));}
                    data.extend(part);
                    ready(Ok(data))
                }).await{Ok(data)=>data,Err(error)=>{yield Err(Failure::Input(InputError::Read(error)));return;}};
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
        }.boxed(), requested,"bedrock")
}

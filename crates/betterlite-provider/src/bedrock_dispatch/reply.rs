use super::{
    converse,
    gateway::{Carried, malformed, provider_error},
    transform::Inputs,
};
use crate::{
    anthropic_dispatch::gateway::{logging, reply::AnthropicReply, runtime::AnthropicRuntime},
    operation::OperationError,
    prepared::body::convert,
};
use betterlite_anthropic::response::{self, ResponseRequest, wire::ResponseEnvelope};
use betterlite_bedrock::{
    agentcore_response::transform::{RawResponse, transform_agentcore_response},
    agentcore_stream::adapter::header_pairs,
    bedrock_http_stream::fake::{self, FakeCall},
    converse_response::request::RawReply,
    invoke_agent_reply::{reply::transform_response, wire::ModelResponse},
    invoke_events::fake::FakeStream,
    invoke_response::{InvokeReply, InvokeReplyCall, RawInvokeReply, decode_invoke_reply},
    moonshot::reply as moonshot,
    qwen_deepseek::{
        QwenProjection, decode_deepseek_reply,
        reply::{Choice, Message, Reply, Usage},
        transform_qwen_response,
    },
    reasoning_stream::buffered::{self, ReplyInput},
    rerank::transport::RerankHttpReply,
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_pre_post::{args::RawBody, context::LogContext};
use betterlite_models::{call_helpers::headers::AdditionalHeaders, decisions::Json};
use betterlite_openai::{
    chat::{FunctionCall, choice_finish_reason, response::ChatResponse},
    chat_choices::{decode_chat_choices, reply::ResponseReply},
    compatible_wire::{self, LogInput, ReplyOptions},
};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use std::str;
use std::time::UNIX_EPOCH;

type Fields = IndexMap<String, Json>;

#[rustfmt::skip]
pub(crate) async fn decode(input:&Inputs<'_>,shared:&AnthropicRuntime,raw:&UpstreamResponse,data:Fields,carried:&Carried)->Result<Vec<u8>,OperationError>{
    let plan=carried.plan.as_deref();
    let json_mode=carried.json_mode;
    let sources=input.runtime.sources;
    let clock=sources.clock;
    let id=format!("chatcmpl-{}",(clock.next_id)());
    let now=DateTime::<Utc>::from((sources.now)()).fixed_offset();
    let model=&input.call.model;
    let (mut state,env)=logging::state(&logging::TracingSink,&shared.redactor,model,&id,now).map_err(malformed)?;
    let mut log=LogContext{state:&mut state,env:&env};
    let headers=header_pairs(&raw.headers);
    let mut fields:Fields=if let Some(call_plan)=plan{
        let reply=RerankHttpReply{status:raw.status,headers,body:raw.body.clone()};
        convert(converse::response(input,shared,call_plan,reply,log)?)?
    }else if input.call.tag == Tag::Moonshot {
        let reply = ResponseReply { status: raw.status, body: &raw.body, headers: &headers.into_iter().collect() };
        let args = LogInput { messages: convert(&input.chat.request.messages)?, data: RawBody::Object(data) };
        let response = moonshot::transform_response(&reply, &mut log, args, clock.next_id)
            .map_err(|error| match error {
                moonshot::ReplyError::Response {status_code, ..} => provider_error(status_code, error),
                moonshot::ReplyError::Parent(_) | moonshot::ReplyError::Shape(_) => malformed(error),
            })?;
        convert(response)?
    }else if matches!(input.call.tag,Tag::OpenAi|Tag::RuntimeChatCompletions)||input.call.target.is_none(){
        compatible(input,raw,data,log,json_mode)?
    }else{
        let message=Message{role:"assistant".to_owned(),content:None,tool_calls:None,provider_specific_fields:None};
        let choice=Choice{index:0,message,finish_reason:Some("stop".to_owned()),provider_specific_fields:None};
        let seed=Reply{id,object:"chat.completion".to_owned(),created:u64::try_from((clock.now)()).map_err(malformed)?,model:model.clone(),choices:vec![choice],usage:Some(Usage::default())};
        let request=Native{input,shared,raw,data,headers,json_mode};
        request.decode(seed,log).await?
    };
    if let Some(alias)=&input.chat.request.model{
        fields.insert("model".to_owned(),Json::Text(alias.clone()));
    }
    serde_json::to_vec(&fields).map_err(malformed)
}

// The native Invoke wrapper fakes an Ai21 stream by running the Converse transform on the buffered answer.
#[rustfmt::skip]
pub(super) fn fake_stream(input:&Inputs<'_>,shared:&AnthropicRuntime,data:&[u8],raw:&UpstreamResponse,json_mode:Option<bool>)->Result<FakeStream,OperationError>{
    let sources=input.runtime.sources;
    let clock=sources.clock;
    let id=format!("chatcmpl-{}",(clock.next_id)());
    let now=(sources.now)();
    let model=&input.call.model;
    let (mut state,env)=logging::state(&logging::TracingSink,&shared.redactor,model,&id,DateTime::<Utc>::from(now).fixed_offset()).map_err(malformed)?;
    let mut log=LogContext{state:&mut state,env:&env};
    let headers=header_pairs(&raw.headers);
    let messages=convert(&input.chat.request.messages)?;
    let call=FakeCall{model,messages:&messages,data:str::from_utf8(data).map_err(malformed)?,json_mode,now};
    fake::buffered(&call,&RawReply{headers:&headers,body:&raw.body},&mut log,&sources).map_err(malformed)
}

#[rustfmt::skip]
fn compatible(input:&Inputs<'_>,raw:&UpstreamResponse,data:Fields,log:LogContext<'_, '_>,json_mode:Option<bool>)->Result<Fields,OperationError>{
    let LogContext{state,env}=log;
    let clock=input.runtime.sources.clock;
    let provider=input.call.target.as_ref().map(|_| "bedrock");
    let options=ReplyOptions{json_mode:json_mode.unwrap_or(false),provider,base_model:None,identifier:clock.next_id,clock:clock.now};
    let args=LogInput{messages:convert(&input.chat.request.messages)?,data:RawBody::Object(data)};
    // The imported OpenAI route uses compatible_wire; only runtime chat completions run B620's reasoning splitter.
    let (response, thoughts) = if input.call.target.is_none() || input.call.tag == Tag::OpenAi {
        let reply = compatible_wire::transform_response(&raw.body, &options, state, env, args).map_err(malformed)?;
        if input.call.target.is_none() {
            return mantle_reply(&raw.body, reply.response);
        }
        if !input.call.stream.0 {
            return convert(reply.response.for_client(None));
        }
        let choices = decode_chat_choices(&raw.body, None, options.json_mode, clock.next_id).map_err(malformed)?;
        let reasoning = choices.into_iter().map(|choice| choice.message.reasoning_content).collect::<Vec<_>>();
        (reply.response, reasoning)
    } else {
        let request = ReplyInput { options, provider_headers: &header_pairs(&raw.headers).into_iter().collect(), existing_additional_headers: &AdditionalHeaders::default() };
        let result = buffered::transform_response(&raw.body, state, env, args, &request).map_err(malformed)?;
        (result.response, result.choices.into_iter().map(|choice| choice.reasoning_content).collect())
    };
    let mut fields: Fields = convert(response.for_client(None))?;
    if let Some(Json::List(choices)) = fields.get_mut("choices") {
        for (choice, source) in choices.iter_mut().zip(thoughts) {
            if let Some(text) = source && let Json::Object(item) = choice && let Some(Json::Object(message)) = item.get_mut("message") {
                message.insert("reasoning_content".to_owned(),Json::Text(text));
            }
        }
    }
    Ok(fields)
}

#[derive(Deserialize)]
struct MantleMetadata {
    choices: Vec<ChoiceMetadata>,
}

#[derive(Deserialize, Serialize)]
struct ChoiceMetadata {
    message: MessageMetadata,
    finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_specific_fields: Option<Fields>,
    #[serde(flatten)]
    extra: Fields,
}

// The compatible decoder has already converted JSON-mode tool calls, including ones with null IDs.
#[derive(Deserialize, Serialize)]
struct MessageMetadata {
    #[serde(rename = "tool_calls", default, skip_serializing)]
    _calls: IgnoredAny,
    #[serde(rename = "content", default, skip_serializing)]
    _content: IgnoredAny,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<MantleFunctionCall>,
    #[serde(flatten)]
    extra: Fields,
}

#[derive(Deserialize, Serialize)]
struct MantleFunctionCall {
    #[serde(flatten)]
    function: FunctionCall,
    #[serde(flatten)]
    extra: Fields,
}

fn mantle_reply(body: &[u8], mut response: ChatResponse) -> Result<Fields, OperationError> {
    let mut raw: MantleMetadata = serde_json::from_slice(body).map_err(malformed)?;
    for (choice, mapped) in raw.choices.iter_mut().zip(response.choices.drain(..)) {
        let (reason, native) = choice_finish_reason(choice.finish_reason.as_deref());
        if let Some(original) = choice
            .finish_reason
            .replace(reason)
            .filter(|_| !native.is_empty())
        {
            choice
                .provider_specific_fields
                .get_or_insert_default()
                .insert("native_finish_reason".to_owned(), Json::Text(original));
        }
        choice.extra.retain(|_, value| !matches!(value, Json::Null));
        if let Some(call) = &mut choice.message.function_call {
            call.extra.retain(|_, value| !matches!(value, Json::Null));
        }
        let message = &mut choice.message.extra;
        message.retain(|_, value| !matches!(value, Json::Null));
        message.insert("content".to_owned(), convert(mapped.message.content)?);
        if let Some(calls) = mapped.message.tool_calls.filter(|calls| !calls.is_empty()) {
            message.insert("tool_calls".to_owned(), convert(calls)?);
        }
    }
    let mut fields: Fields = convert(response)?;
    fields.insert("choices".to_owned(), convert(raw.choices)?);
    Ok(fields)
}

struct Native<'request> {
    input: &'request Inputs<'request>,
    shared: &'request AnthropicRuntime,
    raw: &'request UpstreamResponse,
    data: Fields,
    headers: Vec<(String, String)>,
    json_mode: Option<bool>,
}

impl Native<'_> {
    async fn agent(self, seed: Reply) -> Result<Fields, OperationError> {
        let raw = RawResponse {
            status_code: self.raw.status,
            headers: self.headers,
            body: self.raw.body.clone(),
        };
        let call = self.input.call;
        if call.tag == Tag::InvokeAgent {
            let mut answer: ModelResponse = convert(seed)?;
            transform_response(&raw, &mut answer).map_err(malformed)?;
            return convert(answer);
        }
        let messages: Vec<_> = convert(&self.input.chat.request.messages)?;
        let mut answer: ChatResponse = convert(seed)?;
        transform_agentcore_response(
            &call.model,
            &raw,
            &messages,
            &mut answer,
            &self.shared.counter,
        )
        .await
        .map_err(malformed)?;
        convert(answer)
    }

    #[rustfmt::skip]
    async fn decode(self,seed:Reply,log:LogContext<'_, '_>)->Result<Fields,OperationError>{
        let call=self.input.call;
        if matches!(call.tag, Tag::InvokeAgent | Tag::AgentCore) {
            return self.agent(seed).await;
        }
        let sources=self.input.runtime.sources;
        let messages=&self.input.chat.request.messages;
        let prompt_messages:Vec<_>=convert(messages)?;
        let model=&call.model;
        let status=self.raw.status;
        let counter=CollectedCounter{engine:self.shared.engine.clone()};
        let optional_params=&convert(&call.optional)?;
        let litellm_params=&convert(&call.metadata)?;
        let request_data=&self.data;
        let disable_add_prefix_to_prompt=self.shared.request_flags.disable_add_prefix_to_prompt;
        let body=&self.raw.body;
        if matches!(call.tag,Tag::ClaudePlatform|Tag::Mantle){
            let mut answer=ResponseEnvelope::new(seed.id);
            let raw=response::RawResponse{status,headers:&self.raw.headers,body};
            let request=ResponseRequest{messages:&convert::<_,Vec<_>>(messages)?,optional_params,litellm_params,request_data,json_mode:self.json_mode,now:(sources.clock.now)(),disable_add_prefix_to_prompt};
            response::transform_response(&mut answer,&raw,&request,log,&counter).map_err(malformed)?;
            return convert(AnthropicReply::new(&answer,None));
        }
        let raw=RawInvokeReply{status,headers:&self.headers,body};
        let now=(sources.now)().duration_since(UNIX_EPOCH).map_err(malformed)?.as_secs_f64();
        let args=InvokeReplyCall{model,messages:&convert(messages)?,counted_messages:&prompt_messages,request_data,optional_params,optional:&convert(&call.optional)?,litellm_params,tool_name_mappings:&IndexMap::new(),json_mode:self.json_mode,disable_add_prefix_to_prompt,now,ids:&sources,log};
        if call.tag == Tag::DeepSeekR1 {
            return convert(decode_deepseek_reply(args, &raw, seed, &counter, &counter).await.map_err(malformed)?);
        }
        if matches!(call.tag,Tag::Qwen2|Tag::Qwen3){
            let projection=if call.tag==Tag::Qwen2{QwenProjection::Qwen2}else{QwenProjection::Qwen3};
            return convert(transform_qwen_response(projection,args,&raw,seed).map_err(malformed)?);
        }
        match decode_invoke_reply(args,&raw,convert(seed)?,&counter,&counter).await.map_err(malformed)?{
            InvokeReply::Chat(chat)=>convert(chat.for_client(None)),
            InvokeReply::Anthropic(answer)=>convert(AnthropicReply::new(&answer,None)),
            InvokeReply::Nova(answer)=>convert(answer),
            InvokeReply::Pegasus(answer)=>convert(answer),
        }
    }
}

mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use thiserror::Error;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::errors::Failure;
use crate::endpoint::route::Route;
use crate::endpoint::sse::SSEUsageParser;
use crate::endpoint::usage::usage_from_body;
use crate::relay::{
    RecordGate, RelayReply, ReplyBody, SSE_MEDIA_TYPE, StreamRecorder, error_reply, sdk_stream,
};
use crate::types::JsonObject;

#[derive(Debug, Error)]
#[error("{message}")]
pub struct SdkCallError {
    pub error_type: String,
    pub message: String,
    pub status: Option<u16>,
}

pub enum SdkChunk {
    Bytes(Bytes),
    Text(String),
    Json(JsonObject),
}

pub enum SdkReply {
    Complete {
        body: JsonObject,
        hidden_cost: Option<Decimal>,
    },
    Stream(BoxStream<'static, Result<SdkChunk, SdkCallError>>),
}

#[async_trait]
pub trait SdkCaller: Send + Sync {
    async fn call(&self, args: RequestMap) -> Result<SdkReply, SdkCallError>;
}

#[async_trait]
pub trait SdkCalls: Send + Sync {
    async fn messages(&self, args: RequestMap) -> Result<SdkReply, SdkCallError>;

    async fn chat(&self, args: RequestMap) -> Result<SdkReply, SdkCallError>;

    async fn responses(&self, args: RequestMap) -> Result<SdkReply, SdkCallError>;
}

pub struct LiteLlmSdk {
    pub messages: Arc<dyn SdkCaller>,
    pub chat: Arc<dyn SdkCaller>,
    pub responses: Arc<dyn SdkCaller>,
}

#[async_trait]
impl SdkCalls for LiteLlmSdk {
    async fn messages(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.messages.call(args).await
    }

    async fn chat(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.chat.call(args).await
    }

    async fn responses(&self, args: RequestMap) -> Result<SdkReply, SdkCallError> {
        self.responses.call(args).await
    }
}

struct PreparedCall {
    args: RequestMap,
    stream: bool,
    model: Option<String>,
}

#[must_use]
pub async fn call_sdk(
    endpoint: Arc<ModelEndpoint>,
    calls: &dyn SdkCalls,
    route: Route,
    body: JsonObject,
) -> RelayReply {
    let prepared = match prepare(&endpoint, route, body) {
        Ok(prepared) => prepared,
        Err(error) => return sdk_error_reply(&endpoint, &error),
    };
    let PreparedCall {
        args,
        stream,
        model,
    } = prepared;
    let reply = match invoke(calls, route, args).await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::debug!(
                error_type = %error.error_type,
                "harness endpoint: SDK call failed"
            );
            return sdk_error_reply(&endpoint, &error);
        }
    };
    finish(endpoint, route, stream, model, reply)
}

fn prepare(
    endpoint: &ModelEndpoint,
    route: Route,
    body: JsonObject,
) -> Result<PreparedCall, SdkCallError> {
    let args = sdk_kwargs(endpoint, body)?;
    let stream = matches!(args.get("stream"), Some(Json::Bool(true)));
    let merged = with_stream_options(route, args, stream)?;
    let model = args_cost_model(endpoint.model.as_deref(), &merged);
    Ok(PreparedCall {
        args: merged,
        stream,
        model,
    })
}

async fn invoke(
    calls: &dyn SdkCalls,
    route: Route,
    args: RequestMap,
) -> Result<SdkReply, SdkCallError> {
    match route {
        Route::Messages => calls.messages(args).await,
        Route::Chat => calls.chat(args).await,
        Route::Responses => calls.responses(args).await,
    }
}

fn finish(
    endpoint: Arc<ModelEndpoint>,
    route: Route,
    stream: bool,
    model: Option<String>,
    reply: SdkReply,
) -> RelayReply {
    match reply {
        SdkReply::Stream(source) if stream => {
            let recorder = StreamRecorder {
                endpoint,
                model,
                parser: SSEUsageParser::default(),
                collected: Vec::new(),
                is_sse: true,
                cost: None,
                gate: RecordGate::Always,
            };
            RelayReply::Stream {
                status: 200,
                headers: HeaderMap::new(),
                media_type: Some(SSE_MEDIA_TYPE),
                body: sdk_stream::stream_reply(route, source, recorder),
            }
        }
        SdkReply::Stream(_) => stream_without_flag(&endpoint),
        SdkReply::Complete { body, hidden_cost } => {
            complete_reply(&endpoint, model.as_deref(), body, hidden_cost)
        }
    }
}

fn stream_without_flag(endpoint: &ModelEndpoint) -> RelayReply {
    let failure = Failure {
        error_type: String::from("TypeError"),
        message: String::from("the SDK returned a stream for a call that did not ask to stream"),
        status: None,
    };
    error_reply(endpoint, &failure, None)
}

fn complete_reply(
    endpoint: &ModelEndpoint,
    model: Option<&str>,
    body: JsonObject,
    hidden_cost: Option<Decimal>,
) -> RelayReply {
    let encoded = match serde_json::to_vec(&body) {
        Ok(encoded) => encoded,
        Err(error) => {
            let failure = Failure {
                error_type: String::from("TypeError"),
                message: format!("the SDK answer could not be encoded as JSON: {error}"),
                status: None,
            };
            return error_reply(endpoint, &failure, None);
        }
    };
    let (input, output) = usage_from_body(&encoded);
    endpoint.record(model, input, output, hidden_cost);
    RelayReply::Json {
        status: 200,
        body: ReplyBody::Answer(body),
    }
}

fn sdk_kwargs(endpoint: &ModelEndpoint, body: JsonObject) -> Result<RequestMap, SdkCallError> {
    let mut args = RequestMap::new();
    for (name, value) in body {
        let field: Json = match serde_json::from_value(value) {
            Ok(field) => field,
            Err(source) => {
                return Err(SdkCallError {
                    error_type: String::from("TypeError"),
                    message: format!("the {name} argument is not valid JSON: {source}"),
                    status: None,
                });
            }
        };
        args.insert(name, field);
    }
    if let Some(model) = &endpoint.model {
        args.insert(String::from("model"), Json::Text(model.clone()));
    }
    if let Some(key) = &endpoint.api_key {
        args.insert(
            String::from("api_key"),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
    if let Some(base) = &endpoint.api_base {
        args.insert(String::from("api_base"), Json::Text(base.clone()));
    }
    Ok(args)
}

fn with_stream_options(
    route: Route,
    mut args: RequestMap,
    stream: bool,
) -> Result<RequestMap, SdkCallError> {
    if !stream || !matches!(route, Route::Chat) {
        return Ok(args);
    }
    let mut options = RequestMap::new();
    options.insert(String::from("include_usage"), Json::Bool(true));
    match args.get("stream_options") {
        None | Some(Json::Null) => {}
        Some(Json::Object(caller)) => {
            for (name, value) in caller {
                options.insert(name.clone(), value.clone());
            }
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(SdkCallError {
                error_type: String::from("TypeError"),
                message: String::from("stream_options must be a JSON object"),
                status: None,
            });
        }
    }
    args.insert(String::from("stream_options"), Json::Object(options));
    Ok(args)
}

#[must_use]
pub fn args_cost_model(endpoint_model: Option<&str>, args: &RequestMap) -> Option<String> {
    if let Some(model) = endpoint_model {
        return Some(model.to_owned());
    }
    match args.get("model") {
        Some(Json::Text(model)) => Some(model.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn sdk_error_reply(endpoint: &ModelEndpoint, error: &SdkCallError) -> RelayReply {
    let failure = Failure {
        error_type: error.error_type.clone(),
        message: error.message.clone(),
        status: error.status,
    };
    error_reply(endpoint, &failure, None)
}

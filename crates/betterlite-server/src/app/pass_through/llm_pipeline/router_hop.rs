use std::future::ready;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{
    PassthroughBody, PassthroughCallArgs, PassthroughCallError, PassthroughRelay, PassthroughReply,
    PassthroughRouterCalls as _,
};
use betterlite_core::passthrough_stream::error::PassthroughStreamError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_passthrough::RouterPassthroughCalls;
use betterlite_server_passthrough::passthrough_reply::stream::relay_chunks;
use futures_util::StreamExt as _;

use crate::pass_through_lifecycle::handler::ports::SseByteStream;
use crate::passthrough_route_helpers::relay::UpstreamResponse;
use crate::passthrough_route_helpers::router_relay::{
    RouterPassthrough, RouterPassthroughCall, RouterPassthroughError, RouterPassthroughReply,
};

// Router.allm_passthrough_route for _relay_router_model, over the router's generic call
pub struct RouterHop {
    pub calls: RouterPassthroughCalls,
}

#[async_trait]
impl RouterPassthrough for RouterHop {
    async fn passthrough_route(
        &self,
        call: RouterPassthroughCall,
    ) -> Result<RouterPassthroughReply, RouterPassthroughError> {
        let args = hop_args(call)?;
        match self.calls.allm_passthrough_route(args).await {
            Ok(PassthroughReply {
                status,
                headers,
                body: PassthroughBody::Full(body),
            }) => Ok(RouterPassthroughReply::Buffered(UpstreamResponse {
                status,
                headers,
                body: *body,
            })),
            Ok(PassthroughReply {
                status,
                headers,
                body: PassthroughBody::Stream(relay),
            }) => Ok(RouterPassthroughReply::StatusStream {
                status,
                headers,
                stream: relayed_bytes(relay),
            }),
            Err(PassthroughCallError::UpstreamStatus {
                status,
                headers,
                body,
            }) => Err(RouterPassthroughError::UpstreamStatus(UpstreamResponse {
                status,
                headers,
                body,
            })),
            Err(error) => Err(RouterPassthroughError::Other(error.to_string())),
        }
    }
}

// The relay's arguments; content, data, files, params, headers and cookies are the None _relay_router_model always passes
fn hop_args(call: RouterPassthroughCall) -> Result<PassthroughCallArgs, RouterPassthroughError> {
    let metadata = serde_json::to_value(&call.litellm_metadata)
        .map_err(|error| RouterPassthroughError::Other(error.to_string()))?;
    let mut extra = JsonMap::new();
    extra.insert("stream".to_owned(), JsonValue::Bool(call.stream));
    extra.insert("litellm_metadata".to_owned(), metadata);
    Ok(PassthroughCallArgs {
        method: call.method,
        endpoint: call.endpoint,
        model: call.model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
        request_query_params: Some(call.request_query_params),
        request_headers: Some(call.request_headers.into_iter().collect()),
        content: None,
        data: None,
        files: None,
        json: call.json,
        params: None,
        cookies: None,
        client: None,
        extra,
    })
}

// The relay ends after its first error: a read error reaches the client, any other is logged and ends the stream
fn relayed_bytes(relay: Box<PassthroughRelay>) -> SseByteStream {
    relay_chunks(relay)
        .filter_map(|chunk| {
            ready(match chunk {
                Ok(bytes) => Some(Ok(bytes.to_vec())),
                Err(
                    PassthroughStreamError::StreamRead(error)
                    | PassthroughStreamError::BodyRead(error),
                ) => Some(Err(*error)),
                Err(error) => {
                    tracing::error!(%error, "the router passthrough stream failed");
                    None
                }
            })
        })
        .boxed()
}

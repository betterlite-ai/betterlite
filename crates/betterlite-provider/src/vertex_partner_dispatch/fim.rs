use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_core::api::chat_response_stream::source::AsyncChunkStream;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::codestral_call::error::CodestralCallError;
use betterlite_openai::codestral_call::execute::CodestralCall;
use betterlite_openai::codestral_call::log::{CallLogger, PreCall, StreamPostCall};
use betterlite_openai::codestral_call::plan::{CodestralRequest, Mode, Plan, prepare};
use betterlite_openai::codestral_call::stream::ChunkStream;
use betterlite_openai::codestral_records::RecordSource;
use betterlite_openai::codestral_records::options::CodestralSettings;
use betterlite_openai::codestral_records::reply::{PostCall, PostCallLogger};
use betterlite_openai::compatible_wire::system_clock;
use betterlite_prompts::builtin::Message;
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::{Hub, builtin_entries};
use betterlite_vertex::model_policy::error::VertexAiError;
use futures_util::StreamExt as _;
use uuid::Uuid;

use super::compatible::stream_failure;
use super::http::convert;
use super::{HandlerCall, VertexPartnerResult};

pub(super) async fn execute(
    client: &ProxiedClient,
    call: &HandlerCall,
) -> Result<VertexPartnerResult, VertexAiError> {
    let plan = plan(client, call).await?;
    let source = RecordSource {
        id: Uuid::new_v4(),
        created: system_clock(),
    };
    let executor = CodestralCall {
        client: client.clone(),
    };
    if call
        .optional_params
        .get("stream")
        .and_then(|value| value.as_bool())
        == Some(true)
    {
        let chunks = executor
            .stream(plan, source, Box::new(Discard))
            .map_err(failure)?;
        return Ok(VertexPartnerResult::Stream(BridgeStream::Wire(Box::new(
            FimStream(chunks),
        ))));
    }
    let reply = executor
        .complete(&plan, source, &mut Discard)
        .await
        .map_err(failure)?;
    Ok(VertexPartnerResult::Text(Box::new(reply)))
}

async fn plan(client: &ProxiedClient, call: &HandlerCall) -> Result<Plan, VertexAiError> {
    let messages: Vec<Message> = convert(&call.messages)?;
    let prompts = PromptFactory {
        cache: Mutex::new(builtin_entries()),
        hub: Hub::Unreachable,
    };
    let settings = CodestralSettings::default();
    let headers = BTreeMap::new();
    let request = CodestralRequest {
        api_key: Some(&call.access_token),
        headers: &headers,
        model: &call.model,
        messages: &messages,
        api_base: Some(&call.url),
        custom_prompts: &BTreeMap::new(),
        optional_params: &call.optional_params,
        settings: &settings,
        mode: Mode::Async,
        timeout: call.timeout.unwrap_or(client.limits.read_timeout),
    };
    prepare(&request, &prompts, chrono::Utc::now(), &mut Discard)
        .await
        .map_err(failure)
}

fn failure(error: CodestralCallError) -> VertexAiError {
    VertexAiError {
        status_code: error.status_code().unwrap_or(500),
        message: error.to_string(),
        headers: None,
    }
}

struct Discard;
impl PostCallLogger for Discard {
    fn post_call(&mut self, _call: PostCall<'_>) {}
}
impl CallLogger for Discard {
    fn pre_call(&mut self, _call: PreCall<'_>) {}
    fn stream_post_call(&mut self, _call: StreamPostCall<'_>) {}
}

struct FimStream(ChunkStream);
#[async_trait::async_trait]
impl AsyncChunkStream for FimStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, StreamFailure> {
        match self.0.next().await {
            None => Ok(None),
            Some(Ok(chunk)) => convert(&chunk).map(Some).map_err(stream_failure),
            Some(Err(error)) => Err(stream_failure(error)),
        }
    }
}

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio_util::sync::CancellationToken;

use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_create::error::{InterceptionCause, InterceptionError};
use crate::api::responses_create::interception::DispatchArgs;
use crate::api::responses_create_http::config::Params;
use crate::api::responses_create_http::service::{CreateLive, StreamSetup};
use crate::api::responses_json::decision_json;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_mcp_stream_loop::ResponsesMcpStreamLoop;
use crate::api::responses_mcp_stream_loop::records::{ResponsesMcpStreamLoopInput, ToolExecutor};
use crate::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use crate::api::responses_stream_driver::source::{PayloadSource, SourceFailure};

// B954's loop read one event per pull, the payload shape B953's PayloadEvents decodes
pub(super) struct LiveLoop {
    inner: ResponsesMcpStreamLoop<'static>,
}

#[async_trait]
impl PayloadSource for LiveLoop {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        match self.inner.next().await {
            Ok(Some(result)) => Some(
                serde_json::to_vec(&result.event)
                    .map_err(|error| SourceFailure::Decode(error.to_string())),
            ),
            Ok(None) => None,
            Err(error) => Some(Err(SourceFailure::Decode(error.to_string()))),
        }
    }
}

pub(super) struct LiveDeps<'deps> {
    pub(super) executor: &'deps Arc<dyn ToolExecutor>,
    pub(super) context: CallContext,
    pub(super) limits: ApiLimits,
    pub(super) timeout: Duration,
    pub(super) setup: StreamSetup,
}

pub(super) fn answer(
    round: ResponsesMcpStreamRound,
    deps: LiveDeps<'_>,
) -> Result<CreateLive, InterceptionError> {
    let inner = ResponsesMcpStreamLoop::new(ResponsesMcpStreamLoopInput {
        round,
        executor: Arc::clone(deps.executor),
        context: deps.context,
        limits: deps.limits,
        timeout: deps.timeout,
        cancellation: CancellationToken::new(),
    })
    .map_err(|error| InterceptionError {
        message: error.to_string(),
        source: Some(Box::new(InterceptionCause::from(error))),
    })?;
    Ok(CreateLive {
        setup: deps.setup,
        source: Box::new(LiveLoop { inner }),
    })
}

// the request's model and provider, named the way B1078's own Live answers do (responses_create_http/service.rs)
pub(super) fn setup(args: &DispatchArgs<'_>) -> StreamSetup {
    StreamSetup {
        model: args.model.to_owned(),
        custom_llm_provider: args.custom_llm_provider.unwrap_or_default().to_owned(),
        litellm_metadata: object_params(args.kwargs.get("litellm_metadata")),
        request_data: Some(
            args.kwargs
                .iter()
                .map(|(name, value)| (name.clone(), decision_json(value)))
                .collect(),
        ),
        call_type: Some(String::from("responses")),
    }
}

fn object_params(value: Option<&JsonValue>) -> Option<Params> {
    let JsonValue::Object(fields) = value? else {
        return None;
    };
    let params: IndexMap<String, Json> = fields
        .iter()
        .map(|(name, field)| (name.clone(), decision_json(field)))
        .collect();
    Some(params)
}

use std::collections::VecDeque;

use betterlite_models::decisions::Json;
use betterlite_router::chat_stream_fallback::ChatStreamFallback;
use betterlite_router::chat_stream_fallback::adoption::Streamed;
use betterlite_router::chat_stream_fallback::identity::StreamIdentity;
use betterlite_router::chat_stream_fallback::ports::{Arguments, FallbackResponse, WrapperState};
use betterlite_router::chat_stream_fallback::testing::{
    CloseLog, LaunchLog, ScriptedFallback, ScriptedHold, ScriptedLauncher, ScriptedPrimary,
};
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod report;
mod wire;

use self::report::{chunk_event, error_field, exhausted, launch_field, messages, request, script};
use self::wire::{ChunkEvent, ErrorField, Fields, LaunchField, Payload, WrapperField};

pub(super) const PROVIDER: &str = "openai";

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime =
        Builder::new_current_thread()
            .build()
            .map_err(|error| OperationError::InvalidRequest {
                message: error.to_string(),
            })?;
    let output = runtime.block_on(scenario(&input.0))?;
    Ok(ProbeOutput::ChatStreamFallback(Output(Box::new(output))))
}

// the scripted streams a case starts with: the first attempt and the one fallback it lets through
fn scripted(
    input: &Payload,
    log: &CloseLog,
    launch_log: &LaunchLog,
) -> (ScriptedPrimary, ScriptedLauncher) {
    let model = input.model.as_str();
    let primary = ScriptedPrimary {
        steps: script(model, &input.primary.steps),
        log: log.clone(),
    };
    let replacement = ScriptedFallback {
        steps: script(model, &input.fallback.steps),
        hidden: input.fallback.hidden.clone(),
        headers: input.fallback.headers.clone(),
        repoint: None,
        log: log.clone(),
    };
    let launcher = ScriptedLauncher {
        responses: VecDeque::from([Ok(FallbackResponse::Stream(Box::new(replacement)))]),
        exhausted: exhausted(model),
        log: launch_log.clone(),
    };
    (primary, launcher)
}

// the wrapper's starting identity and the request the fallback walk reads
fn request_arguments(input: &Payload) -> (WrapperState, Arguments) {
    let state = WrapperState {
        model: input.model.clone(),
        provider: Some(PROVIDER.to_owned()),
        hidden_params: input.primary.hidden.clone(),
        response_headers: input.primary.headers.clone(),
    };
    let arguments = Arguments {
        model_group: input.model.clone(),
        messages: messages(),
        kwargs: request(input.model.as_str()),
        aliases: AliasMap::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
    };
    (state, arguments)
}

// the wrapper around the scripted first attempt, driven until it ends, fails, or the case stops pulling
async fn scenario(input: &Payload) -> Result<Fields, OperationError> {
    let log = CloseLog::default();
    let launch_log = LaunchLog::default();
    let (primary, launcher) = scripted(input, &log, &launch_log);
    let (state, arguments) = request_arguments(input);
    let mut service = ChatStreamFallback::new(
        Box::new(primary),
        Box::new(launcher),
        Some(Box::new(ScriptedHold { log: log.clone() })),
        state,
        arguments,
    );
    let (events, error) = pull(&mut service, input.takes).await?;
    service.close().await;
    let identity = StreamIdentity::from(&service);
    Ok(Fields {
        events,
        error,
        closes: log.entries(),
        launches: launch_log
            .entries()
            .iter()
            .map(launch_field)
            .collect::<Result<Vec<LaunchField>, OperationError>>()?,
        wrapper: WrapperField {
            provider: identity.provider.map(str::to_owned),
            hidden_params: identity.hidden_params.clone(),
            response_headers: identity.response_headers.cloned(),
            adopted: identity.adopted,
        },
    })
}

// the reference's async for over the wrapper, then its aclose: a failure is the stream's answer
async fn pull(
    service: &mut ChatStreamFallback,
    takes: Option<usize>,
) -> Result<(Vec<ChunkEvent>, Option<ErrorField>), OperationError> {
    let mut events = Vec::new();
    while takes.is_none_or(|limit| events.len() < limit) {
        match service.next().await {
            Ok(Some(Streamed::Chunk(item))) => events.push(chunk_event(*item)),
            Ok(Some(Streamed::Empty)) => {
                return Err(OperationError::InvalidRequest {
                    message: String::from("the scripted fallback ended without a chunk"),
                });
            }
            Ok(None) => break,
            Err(error) => return Ok((events, Some(error_field(&error)?))),
        }
    }
    Ok((events, None))
}

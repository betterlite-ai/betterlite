use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::responses_stream_fallback::adoption::Streamed;
use betterlite_router::responses_stream_fallback::ports::{
    Arguments, FallbackResponse, WrapperState,
};
use betterlite_router::responses_stream_fallback::testing::{
    CloseLog, LaunchLog, ScriptedFallback, ScriptedLauncher, ScriptedPrimary,
};
use betterlite_router::responses_stream_fallback::{ResponsesStreamFallback, StreamIdentity};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tokio::runtime::Builder;
mod report;
mod wire;
use self::report::{
    ErrorField, EventField, Fields, LaunchField, error_field, event_field, launch_field,
    wrapper_field,
};
use self::wire::{Payload, exhausted, request, script};
pub(super) const PROVIDER: &str = "openai";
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
    Ok(ProbeOutput::ResponsesStreamFallback(Output(Box::new(
        output,
    ))))
}
async fn scenario(input: &Payload) -> Result<Fields, OperationError> {
    let log = CloseLog::default();
    let launch_log = LaunchLog::default();
    let primary = ScriptedPrimary {
        steps: script(&input.model, &input.primary.steps)?,
        collected: Vec::new(),
        completed: None,
        log: log.clone(),
    };
    let launcher = fallback_launcher(input, &log, &launch_log)?;
    let state = WrapperState {
        model: input.model.clone(),
        provider: Some(PROVIDER.to_owned()),
        hidden_params: input.primary.hidden.clone(),
    };
    let arguments = Arguments {
        model_group: input.model.clone(),
        kwargs: request(input),
        aliases: AliasMap::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
    };
    let mut service =
        ResponsesStreamFallback::new(Box::new(primary), Box::new(launcher), state, arguments);
    let (events, error) = pull(&mut service).await?;
    service.close().await;
    let identity = StreamIdentity::from(&service);
    Ok(Fields {
        events,
        error,
        closes: log.entries(),
        launches: collect_launches(&launch_log)?,
        wrapper: wrapper_field(&identity)?,
    })
}

fn fallback_launcher(
    input: &Payload,
    log: &CloseLog,
    launch_log: &LaunchLog,
) -> Result<ScriptedLauncher, OperationError> {
    let fallback = ScriptedFallback {
        steps: script(&input.model, &input.fallback.steps)?,
        hidden: input.fallback.hidden.clone(),
        log: log.clone(),
    };
    Ok(ScriptedLauncher {
        responses: VecDeque::from([Ok(FallbackResponse::Stream(Box::new(fallback)))]),
        exhausted: exhausted(&input.model),
        log: launch_log.clone(),
    })
}

fn collect_launches(log: &LaunchLog) -> Result<Vec<LaunchField>, OperationError> {
    log.entries()
        .iter()
        .map(launch_field)
        .collect::<Result<Vec<LaunchField>, OperationError>>()
}

async fn pull(
    service: &mut ResponsesStreamFallback,
) -> Result<(Vec<EventField>, Option<ErrorField>), OperationError> {
    let mut events = Vec::new();
    loop {
        match service.next().await {
            Ok(Some(Streamed::Event(item))) => events.push(event_field(*item)?),
            Ok(Some(Streamed::Response(_))) => {
                return Err(OperationError::InvalidRequest {
                    message: String::from("the scripted fallback returned a whole response"),
                });
            }
            Ok(None) => return Ok((events, None)),
            Err(error) => return Ok((events, Some(error_field(&error)?))),
        }
    }
}

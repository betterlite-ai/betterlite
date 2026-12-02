use std::collections::VecDeque;

use betterlite_models::decisions::Json;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::native_stream_fallback::ports::{Arguments, WrapperState};
use betterlite_router::native_stream_fallback::testing::{
    CloseLog, LaunchLog, ScriptedLauncher, ScriptedPrimary,
};
use betterlite_router::native_stream_fallback::{NativeStreamFallback, StreamIdentity};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

mod report;
mod wire;

use self::report::{ErrorField, Fields, LaunchField, WrapperField, error_field, launch_field};
use self::wire::{Payload, fallback_response, rate_limit, request, script};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

pub(super) const PROVIDER: &str = "anthropic";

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
    Ok(ProbeOutput::NativeStreamFallback(Output(Box::new(output))))
}

async fn scenario(input: &Payload) -> Result<Fields, OperationError> {
    let (mut service, log, launch_log) = build(input);
    let (events, error) = pull(&mut service).await?;
    service.close().await;
    let identity = StreamIdentity::from(&service);
    let launches: Vec<LaunchField> = launch_log.entries().iter().map(launch_field).collect();
    Ok(Fields {
        events,
        error,
        closes: log.entries(),
        launches,
        wrapper: WrapperField {
            model: identity.model.map(str::to_owned),
            hidden_params: identity.hidden_params.clone(),
            adopted: identity.adopted,
        },
    })
}

fn build(input: &Payload) -> (NativeStreamFallback, CloseLog, LaunchLog) {
    let log = CloseLog::default();
    let launch_log = LaunchLog::default();
    let primary_model = input
        .primary
        .model
        .clone()
        .unwrap_or_else(|| input.model.clone());
    let primary = ScriptedPrimary {
        steps: script(&primary_model, &input.primary.steps),
        model: primary_model,
        log: log.clone(),
    };
    let launcher = ScriptedLauncher {
        responses: VecDeque::from([Ok(fallback_response(input, &log))]),
        exhausted: mid_stream_failure(
            rate_limit("exhausted", &input.model),
            String::new(),
            false,
            &input.model,
            Some(PROVIDER),
        ),
        log: launch_log.clone(),
    };
    let state = WrapperState {
        hidden_params: input.primary.hidden.clone(),
    };
    let arguments = Arguments {
        model_group: input.model.clone(),
        kwargs: request(input),
        aliases: AliasMap::new(),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        can_fall_back: input.can_fall_back,
        refusal_fallback_available: input.can_fall_back,
    };
    let service =
        NativeStreamFallback::new(Box::new(primary), Box::new(launcher), state, arguments);
    (service, log, launch_log)
}

async fn pull(
    service: &mut NativeStreamFallback,
) -> Result<(Vec<String>, Option<ErrorField>), OperationError> {
    let mut events = Vec::new();
    loop {
        match service.next().await {
            Ok(Some(frame)) => {
                events.push(String::from_utf8(frame).map_err(|error| {
                    OperationError::InvalidRequest {
                        message: error.to_string(),
                    }
                })?);
            }
            Ok(None) => return Ok((events, None)),
            Err(error) => return Ok((events, Some(error_field(&error)?))),
        }
    }
}

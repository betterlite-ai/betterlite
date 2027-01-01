use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_core::api::summary_execution::completion::{SummaryCall, SummaryCallFailure};
use betterlite_core::api::summary_execution::extract::{
    CompletionAnswer, CompletionChoice, ExtractionError, extract_usage,
};
use betterlite_logging::logging_failure::FailureTiming;
use betterlite_logging::logging_metadata::params::metadata_from_litellm_params;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::decisions::Json as Decision;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_router::deployment_clients::request::{DeploymentView, RequestContext};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use serde::Serialize;
use serde_json::Number;
use thiserror::Error;

use super::logging::BridgeLogging;
use crate::app::inference::failure_logging::call_exception;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::logging::{LoggingRequest, build_state};

#[derive(Debug, Error)]
pub(in super::super) enum SummaryLogError {
    #[error(transparent)]
    Setup(#[from] PreCallFailure),
    #[error(transparent)]
    Routing(#[from] FallbackError),
    #[error(transparent)]
    Environment(#[from] LoggingStateError),
    #[error(transparent)]
    Usage(#[from] ExtractionError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Serialize)]
struct SummaryInput<'call> {
    model: &'call str,
    messages: &'call [Json],
    litellm_metadata: &'call Object,
}

pub(in super::super) fn start(
    logging: &BridgeLogging,
    call: &SummaryCall<'_>,
    deployment: &ChatDeployment,
    api_base: Option<&str>,
    aliases: &AliasMap,
) -> Result<LoggingState, SummaryLogError> {
    let input = SummaryInput {
        model: &deployment.litellm_model,
        messages: call.messages,
        litellm_metadata: call.metadata,
    };
    let mut data = serde_json::from_value::<JsonMap>(serde_json::to_value(input)?)?;
    let request = LoggingRequest {
        data: &mut data,
        route_type: RouteType::Completion,
        start_time: logging.success.handler.clock.now(),
        call_id: &(logging.streams.next_id)().to_string(),
        loggers: logging.loggers.as_ref(),
        redactor: &logging.redactor,
    };
    let mut state = build_state(request)?;
    let mut params = deployment_params(&state, deployment, api_base);
    update_kwargs_before_fallbacks(&mut params, call.model, aliases, "metadata")?;
    let (model, provider) = match &deployment.provider {
        Provider::OpenAi { model } => (model, Decision::Text("openai".to_owned())),
        Provider::Unsupported { model } => (model, Decision::Null),
    };
    let update = CallUpdate {
        model: Some(model.clone()),
        user: call.user.map(str::to_owned),
        optional_params: model_parameters(call),
        additional_params: JsonObject::from([("custom_llm_provider".to_owned(), provider)]),
    };
    update_environment_variables(&mut state, &params, update)?;
    Ok(state)
}

fn model_parameters(call: &SummaryCall<'_>) -> JsonObject {
    let mut params = JsonObject::from([(
        "max_tokens".to_owned(),
        Decision::Number(Number::from(call.max_tokens)),
    )]);
    if let Some(user) = call.user {
        params.insert("user".to_owned(), Decision::Text(user.to_owned()));
    }
    params
}

fn deployment_params(
    state: &LoggingState,
    deployment: &ChatDeployment,
    declared_base: Option<&str>,
) -> JsonObject {
    let api_base = declared_base.map(|base| Decision::Text(base.to_owned()));
    let model_info =
        JsonObject::from([("id".to_owned(), Decision::Text(deployment.model_id.clone()))]);
    let mut context = RequestContext::default();
    // The limiter reads the same metadata slot as the router, including the parent's key.
    context
        .metadata
        .extend(metadata_from_litellm_params(&state.litellm_params));
    context.update(&DeploymentView {
        model_name: &deployment.model_group,
        model: &deployment.litellm_model,
        api_base: api_base.as_ref(),
        model_info: &model_info,
        tags: &[],
        credential_name: None,
        tools: &[],
        tool_choice: None,
    });
    JsonObject::from([
        ("metadata".to_owned(), Decision::Object(context.metadata)),
        (
            "model_info".to_owned(),
            Decision::Object(context.model_info),
        ),
        ("api_base".to_owned(), api_base.unwrap_or(Decision::Null)),
        (
            "litellm_trace_id".to_owned(),
            Decision::Text(state.litellm_trace_id.clone()),
        ),
    ])
}

#[derive(Serialize)]
struct SummaryReply<'call> {
    object: &'static str,
    model: &'call str,
    choices: Option<&'call [CompletionChoice]>,
    usage: ChatUsage,
}

// ExecutorCompletion keeps the two token counts. The limiter also reads the chat object type and total.
pub(in super::super) fn log(
    exit: &SuccessExit,
    state: LoggingState,
    answer: &CompletionAnswer,
) -> Result<(), SummaryLogError> {
    let answered_at = exit.handler.clock.now();
    let counts = extract_usage(answer)?;
    let reply = SummaryReply {
        object: "chat.completion",
        model: &state.model,
        choices: answer.choices.as_deref(),
        usage: ChatUsage {
            prompt_tokens: counts.input_tokens,
            completion_tokens: counts.output_tokens,
            total_tokens: counts.input_tokens.saturating_add(counts.output_tokens),
            prompt_tokens_details: None,
            completion_tokens_details: None,
            passthrough: BTreeMap::new(),
        },
    };
    let full = chat_reply(&serde_json::to_vec(&reply)?, answered_at)?;
    exit.log_full_reply(&Arc::new(Mutex::new(state)), full);
    Ok(())
}

// the summary's own acompletion logs its failure before the editor forwards the request uncompacted
pub(in super::super) async fn log_failure(
    logging: &BridgeLogging,
    started: Result<LoggingState, SummaryLogError>,
    failure: &SummaryCallFailure,
) {
    match started {
        Ok(state) => {
            let timing = FailureTiming {
                start_time: state.start_time,
                end_time: logging.success.handler.clock.now(),
            };
            let exception = call_exception(&failure.message, None, &[]);
            logging
                .log_failure(&Arc::new(Mutex::new(state)), exception, timing)
                .await;
        }
        Err(error) => tracing::warn!(%error, "the failed compaction summary could not be logged"),
    }
}

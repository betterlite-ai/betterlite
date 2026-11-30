use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_logging::passthrough_logging_state::usage::{
    PassThroughCallState, apply_upstream_reported_usage,
};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_passthrough::pass_through_logging::log_payload::PassthroughLogPayload;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use betterlite_server_passthrough::pass_through_logging::success_completion::early_exit::EarlyExitHandlers;
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::{
    ExchangeBody, UpstreamExchange,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::input::CompletionInput;
use betterlite_server_passthrough::pass_through_logging::success_completion::path::{
    CompletionPath, CompletionRoute, select_completion_path,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Builder;

mod records;

use records::{Normalizer, Recorder, details_of};

const LOGGING_INIT: &str = r#"{"model":"fixture-model","call_type":"pass_through_endpoint","start_time":"2024-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"function-1","stream":false}"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    url_route: String,
    custom_llm_provider: Option<String>,
    request_method: String,
    request_headers: IndexMap<String, String>,
    response_headers: IndexMap<String, String>,
    status_code: u16,
    body: Option<Vec<u8>>,
    response_body: Option<PassThroughResponseBody>,
    request_body: JsonMap,
    result: String,
    start_time: DateTime<FixedOffset>,
    end_time: DateTime<FixedOffset>,
    cache_hit: bool,
    payload: PayloadInput,
}

// LiteLLM's PassthroughStandardLoggingPayload; the cost is a decimal from the moment it is read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadInput {
    url: String,
    request_method: Option<String>,
    request_body: Option<Value>,
    response_body: Option<Value>,
    cost_per_request: Option<Decimal>,
}

#[derive(Serialize)]
struct Answer {
    path: &'static str,
    early_exit: Value,
    dispatch: Value,
    details: Value,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build().or_value_error()?;
        runtime.block_on(answer(input))
    }
}

async fn answer(input: &Input) -> HelperResult {
    let (path, recorder, logging_obj) = complete(input).await?;
    let (early_exit, dispatch) = recorder.records();
    serde_json::to_value(Answer {
        path: path_name(path),
        early_exit,
        dispatch,
        details: details_of(&logging_obj),
    })
    .or_value_error()
}

async fn complete(
    input: &Input,
) -> Result<(CompletionPath, Arc<Recorder>, Arc<StreamLoggingObject>), Box<HelperError>> {
    let exchange = exchange_of(input)?;
    let mut call_log = logging_state()?;
    let mut state = PassThroughRequestState {
        call: PassThroughCallState::default(),
        payload: PassthroughLogPayload {
            url: input.payload.url.clone(),
            request_method: input.payload.request_method.clone(),
            request_body: input.payload.request_body.clone(),
            response_body: input.payload.response_body.clone(),
            cost_per_request: input.payload.cost_per_request,
        },
    };
    let _reported = apply_upstream_reported_usage(&mut state.call, &exchange.response_headers);
    let recorder = Arc::new(Recorder::default());
    let logging_obj = Arc::new(logging_object(Arc::clone(&recorder), logging_state()?));
    let route = CompletionRoute {
        url_route: &input.url_route,
        custom_llm_provider: input.custom_llm_provider.as_deref(),
        request_method: &exchange.request_method,
        request_headers: &exchange.request_headers,
    };
    let path = select_completion_path(&route);
    let call = completion_input(input, &exchange, &mut call_log, &mut state, &logging_obj);
    completion_of(&recorder)
        .complete(call)
        .await
        .or_value_error()?;
    Ok((path, recorder, logging_obj))
}

fn completion_of(recorder: &Arc<Recorder>) -> PassThroughSuccessCompletion {
    PassThroughSuccessCompletion::new(
        Arc::new(PassThroughEndpointLogging {
            injected_log_dispatch: None,
        }),
        Arc::new(Normalizer),
        EarlyExitHandlers {
            tinyfish: Arc::<Recorder>::clone(recorder),
            assemblyai: Arc::<Recorder>::clone(recorder),
            transcribe: Arc::<Recorder>::clone(recorder),
        },
    )
}

fn completion_input<'input>(
    input: &'input Input,
    exchange: &'input UpstreamExchange,
    call_log: &'input mut LoggingState,
    state: &'input mut PassThroughRequestState,
    logging_obj: &Arc<StreamLoggingObject>,
) -> CompletionInput<'input> {
    CompletionInput {
        logging_obj: Arc::clone(logging_obj),
        call_log,
        upstream: exchange,
        response_body: input.response_body.clone(),
        url_route: &input.url_route,
        result: &input.result,
        start_time: input.start_time,
        end_time: input.end_time,
        cache_hit: input.cache_hit,
        request_body: input.request_body.clone(),
        custom_llm_provider: input.custom_llm_provider.as_deref(),
        state,
        kwargs: PassThroughLoggingKwargs::default(),
    }
}

fn exchange_of(input: &Input) -> Result<UpstreamExchange, Box<HelperError>> {
    Ok(UpstreamExchange {
        status_code: input.status_code,
        response_headers: headers_of(&input.response_headers)?,
        request_method: Method::from_bytes(input.request_method.as_bytes()).or_value_error()?,
        request_url: input.url_route.parse().or_value_error()?,
        request_headers: headers_of(&input.request_headers)?,
        body: body_of(input.body.as_deref()),
    })
}

fn headers_of(entries: &IndexMap<String, String>) -> Result<HeaderMap, Box<HelperError>> {
    let mut headers = HeaderMap::new();
    for (name, value) in entries {
        let header_name = HeaderName::from_bytes(name.as_bytes()).or_value_error()?;
        let header_value = HeaderValue::from_str(value).or_value_error()?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

fn body_of(body: Option<&[u8]>) -> ExchangeBody {
    body.map_or_else(
        || ExchangeBody::NotRead,
        |bytes| ExchangeBody::Bytes(Bytes::copy_from_slice(bytes)),
    )
}

fn logging_state() -> Result<LoggingState, Box<HelperError>> {
    let init: LoggingInit = serde_json::from_str(LOGGING_INIT).or_value_error()?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_value_error()?;
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || "b3607-trace".to_owned(),
        || Duration::ZERO,
    )
    .or_value_error()
}

fn logging_object(recorder: Arc<Recorder>, logging: LoggingState) -> StreamLoggingObject {
    StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        })),
        dispatch: recorder,
    }
}

const fn path_name(path: CompletionPath) -> &'static str {
    match path {
        CompletionPath::TinyfishSkip => "tinyfish_skip",
        CompletionPath::TinyfishAsyncRun => "tinyfish_async_run",
        CompletionPath::AssemblyAiSkip => "assembly_ai_skip",
        CompletionPath::AssemblyAiLog => "assembly_ai_log",
        CompletionPath::LangfuseSkip => "langfuse_skip",
        CompletionPath::TranscribeSchedule => "transcribe_schedule",
        CompletionPath::Normalize => "normalize",
    }
}

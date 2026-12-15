use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_core::stream_log_assembly::{LoggedStreamAssembler, gemini};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::StreamAssembler as _;
use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};
use betterlite_models::decisions::{Extra, Json};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};

#[path = "../../../../../crates/betterlite-core/src/stream_log_assembly/vertex.rs"]
mod vertex;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Assemble,
    LoggedResult,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ResultKind {
    Chat,
    #[default]
    Other,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upstream {
    status_code: u16,
    headers: BTreeMap<String, String>,
    body: String,
}

impl TryFrom<&Upstream> for UpstreamResponse {
    type Error = Box<HelperError>;
    fn try_from(raw: &Upstream) -> Result<Self, Self::Error> {
        let mut headers = HeaderMap::new();
        for (name, value) in &raw.headers {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).or_value_error()?,
                HeaderValue::from_bytes(value.as_bytes()).or_value_error()?,
            );
        }
        Ok(Self {
            status: raw.status_code,
            headers,
            body: raw.body.as_bytes().to_vec(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    step: Step,
    stream: Option<bool>,
    call_type: String,
    result: Json,
    #[serde(default)]
    result_kind: ResultKind,
    #[serde(default)]
    optional_params: Extra,
    httpx_response: Option<Upstream>,
    streamed_anthropic_message_id: Option<String>,
    call_details_usage: Option<Extra>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let mut logging = logging_state(input)?;
        let assembler = LoggedStreamAssembler {
            chat: ChatStreamAssembler,
            gemini: vertex::transform,
        };
        let result = match input.result_kind {
            ResultKind::Chat => SuccessResult::Chat(input.result.clone()),
            ResultKind::Other => SuccessResult::Other(input.result.clone()),
        };
        let mut response = match input.step {
            Step::Assemble => {
                let Some(assembled) = assembler.assemble(&logging, &result, SuccessMode::Async)
                else {
                    return Ok(Value::Null);
                };
                assembled
            }
            Step::LoggedResult => {
                let Ok(logged) = assembler.logged_result(&mut logging, result) else {
                    return Ok(json!({"failed":true}));
                };
                logged.response().clone()
            }
        };
        let hidden = if let Json::Object(fields) = &mut response {
            fields.shift_remove("_hidden_params")
        } else {
            None
        };
        Ok(
            json!({"response":response,"hidden_params":hidden.unwrap_or_else(||Json::Object(Extra::new()))}),
        )
    }
}

fn logging_state(input: &Input) -> Result<LoggingState, Box<HelperError>> {
    let init = serde_json::from_value(json!({
        "model":"oracle-model","call_type":input.call_type,"messages":[],
        "stream":input.stream,"start_time":"2026-01-01T00:00:00Z",
        "litellm_call_id":"oracle","function_id":"oracle"
    }))?;
    let mut logging = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_value_error()?,
        || "oracle".to_owned(),
        Duration::default,
    )
    .or_value_error()?;
    logging.optional_params.clone_from(&input.optional_params);
    logging.httpx_response = input
        .httpx_response
        .as_ref()
        .map(UpstreamResponse::try_from)
        .transpose()?;
    logging
        .streamed_anthropic_message_id
        .clone_from(&input.streamed_anthropic_message_id);
    if let Some(usage) = &input.call_details_usage {
        logging
            .model_call_details
            .insert("usage".to_owned(), Json::Object(usage.clone()));
    }
    Ok(logging)
}

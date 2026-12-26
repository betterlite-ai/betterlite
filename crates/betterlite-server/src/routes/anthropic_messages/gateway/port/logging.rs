use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::callback_logger::event::UpstreamRequest;
use betterlite_logging::logging_failure::request_redaction::{
    RequestRedaction, request_redacts_messages,
};
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::host::GatewayHost;
use super::{MessagesFailure, PortError};

fn inputs(sent: &UpstreamRequest) -> Result<PreCall, PortError> {
    let text = String::from_utf8_lossy(&sent.body);
    let body = serde_json::from_str(&text)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    let headers = sent
        .headers
        .iter()
        .map(|(key, value)| {
            let value_text = String::from_utf8_lossy(value.as_bytes()).into_owned();
            (key.to_string(), Json::Text(value_text))
        })
        .collect();
    let message = IndexMap::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text(text.into_owned())),
    ]);
    Ok(PreCall {
        input: Json::List(vec![Json::Object(message)]),
        model: None,
        additional_args: AdditionalArgs {
            api_base: Some(sent.url.to_string()),
            headers: Some(headers),
            complete_input_dict: Some(RawBody::Object(body)),
            request_str: None,
            openai_sdk: None,
            passthrough: IndexMap::new(),
        },
    })
}

pub(super) fn record(
    host: &GatewayHost,
    state: &Mutex<LoggingState>,
    sent: UpstreamRequest,
    provider: &str,
) -> Result<(), PortError> {
    let call = inputs(&sent)?;
    let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
    let redaction = request_redacts_messages(&held, Settings::default());
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: redaction == RequestRedaction::Redact,
            key_info: false,
        },
        redactor: &host.anthropic.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: (host.clock)(),
    };
    held.custom_llm_provider = Some(provider.to_owned());
    held.model_call_details.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(provider.to_owned()),
    );
    held.upstream_request = Some(sent);
    held.httpx_response = None;
    pre_call(&mut held, &call, &env)
        .map(|_output| ())
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
}

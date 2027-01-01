use std::str::{Utf8Error, from_utf8};
use std::sync::PoisonError;

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_logging::callback_logger::event::UpstreamRequest;
use betterlite_logging::logging_failure::request_redaction::{
    RequestRedaction, request_redacts_messages,
};
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::masking::masked_tool_credentials;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::{MessagesFailure, NativeRequest, PortError};

fn inputs(sent: &UpstreamRequest) -> Result<PreCall, PortError> {
    let invalid_utf8 = |error: Utf8Error| MessagesFailure::plain(error.to_string()).into_native();
    let text = from_utf8(&sent.body).map_err(invalid_utf8)?;
    let invalid_json =
        |error: serde_json::Error| MessagesFailure::plain(error.to_string()).into_native();
    let body = serde_json::from_str(text).map_err(invalid_json)?;
    let masked = masked_tool_credentials(&body).map_err(invalid_json)?;
    let content = if masked == body {
        text.to_owned()
    } else {
        serde_json::to_string(&masked).map_err(invalid_json)?
    };
    let mut headers = IndexMap::new();
    for (key, value) in &sent.headers {
        let value_text = from_utf8(value.as_bytes()).map_err(invalid_utf8)?;
        headers.insert(key.to_string(), Json::Text(value_text.to_owned()));
    }
    let message = IndexMap::from([
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::Text(content)),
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
    native: &NativeRequest,
    request: &OutboundRequest,
    provider: &str,
) -> Result<(), PortError> {
    let (Some(state), RequestBody::Json(body)) = (&native.logging, &request.body) else {
        return Ok(());
    };
    let sent = UpstreamRequest {
        url: request.url.clone(),
        headers: request.headers.clone(),
        body: body.clone(),
    };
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
        redactor: &native.host.anthropic.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: (native.host.clock)(),
    };
    held.custom_llm_provider = Some(provider.to_owned());
    let name = Json::Text(provider.to_owned());
    held.model_call_details
        .insert("custom_llm_provider".to_owned(), name);
    held.upstream_request = Some(sent);
    held.httpx_response = None;
    pre_call(&mut held, &call, &env)
        .map(|_output| ())
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))
}

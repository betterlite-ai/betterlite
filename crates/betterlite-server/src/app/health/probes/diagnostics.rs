use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use betterlite_http::proxy::handoff::RequestObserver;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::masking::mask_extra_fields;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::request::is_credential_header;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_router::model_catalog_lookup::fields::text;
use opentelemetry::Context;

use crate::api::responses_read_routes::processor::ServerProcessor;
use crate::app::inference::router_calls::text_executors::ProviderCall;

struct ProbeLog {
    state: Arc<Mutex<LoggingState>>,
    redactor: Arc<Redactor>,
    api_base: String,
    text_headers: Vec<String>,
}

pub(super) fn context(call: &ProviderCall<'_>) -> Context {
    let Some(log) = &call.request.logging else {
        return Context::current();
    };
    // The native text handler uses its default headers only when the caller supplied none.
    let text_headers = if let Some(Json::Object(fields)) = call.request.args.get("headers") {
        fields.keys().cloned().collect()
    } else {
        vec!["content-type".to_owned(), "Authorization".to_owned()]
    };
    let observer: Arc<dyn RequestObserver> = Arc::new(ProbeLog {
        state: Arc::clone(&log.state),
        redactor: Arc::clone(&call.server.redactor),
        api_base: call.row.api_base.clone(),
        text_headers,
    });
    Context::current_with_value(observer)
}

fn visible_headers(headers: &HeaderMap, names: &[String]) -> JsonObject {
    let sensitive = SensitiveDataMasker::default();
    names
        .iter()
        .filter_map(|name| {
            let value = headers.get(name.as_str())?;
            let shown = if is_credential_header(&name.to_ascii_lowercase())
                || sensitive.is_sensitive_key(name, &[])
            {
                REDACTED
            } else {
                value.to_str().unwrap_or(REDACTED)
            };
            Some((name.clone(), Json::Text(shown.to_owned())))
        })
        .collect()
}

impl RequestObserver for ProbeLog {
    fn before_send(&self, headers: &HeaderMap, bytes: &[u8]) {
        let Ok(mut body) = serde_json::from_slice::<JsonObject>(bytes) else {
            return;
        };
        // Token exchanges may use the same client. Only the provider request belongs in /health.
        let Some(input) = ["messages", "prompt", "input"]
            .into_iter()
            .find(|field| body.contains_key(*field))
        else {
            return;
        };
        let names = body.keys().cloned().collect::<Vec<_>>();
        if mask_extra_fields(&mut body, &names).is_err() {
            tracing::warn!("could not sanitize health probe body");
            return;
        }
        let selected = match input {
            "messages" => Some(visible_headers(headers, &["Authorization".to_owned()])),
            "prompt" => Some(visible_headers(headers, &self.text_headers)),
            _ => None,
        };
        let event = PreCall {
            input: body.get(input).cloned().unwrap_or(Json::Null),
            model: text(&body, "model").map(str::to_owned),
            additional_args: AdditionalArgs {
                api_base: Some(self.api_base.clone()),
                headers: selected,
                complete_input_dict: Some(RawBody::Object(body)),
                request_str: None,
                openai_sdk: None,
                passthrough: JsonObject::new(),
            },
        };
        let env = ServerProcessor::env(&self.redactor);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if pre_call(&mut state, &event, &env).is_err() {
            tracing::warn!("could not log the health probe request");
        }
    }
}

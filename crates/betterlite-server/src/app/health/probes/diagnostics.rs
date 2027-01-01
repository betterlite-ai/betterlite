use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{HeaderMap, HeaderName};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::proxy::handoff::RequestObserver;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::masking::mask_extra_fields;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::request::is_credential_header;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_router::model_catalog_lookup::fields::text;
use opentelemetry::Context;
use url::Url;

use crate::api::responses_read_routes::processor::ServerProcessor;
use crate::app::inference::router_calls::text_executors::ProviderCall;

struct ProbeLog {
    state: Arc<Mutex<LoggingState>>,
    redactor: Arc<Redactor>,
    api_base: String,
    operation: Operation,
    extra_body: Vec<String>,
}

enum Operation {
    Embedding,
    Bedrock,
    Chat,
    Text(Vec<String>),
}

pub(super) fn context(call: &ProviderCall<'_>, endpoint: Option<CompletionEndpoint>) -> Context {
    let Some(log) = &call.request.logging else {
        return Context::current();
    };
    // Keep SDK argument names before the transport merges them, then read the sanitized values at handoff.
    let names = |key: &str| {
        call.fields
            .get(key)
            .and_then(JsonValue::as_object)
            .into_iter()
            .flat_map(|fields| fields.keys().cloned())
    };
    let operation = match endpoint {
        Some(CompletionEndpoint::Text) => {
            Operation::Text(names("headers").chain(names("extra_headers")).collect())
        }
        Some(CompletionEndpoint::Chat) => Operation::Chat,
        None if matches!(
            Adapter::select(&call.row, &call.server.executor.model_cost),
            Some((Adapter::Bedrock, _))
        ) =>
        {
            Operation::Bedrock
        }
        None => Operation::Embedding,
    };
    let observer: Arc<dyn RequestObserver> = Arc::new(ProbeLog {
        state: Arc::clone(&log.state),
        redactor: Arc::clone(&call.server.redactor),
        api_base: call.row.api_base.clone(),
        operation,
        extra_body: names("extra_body").collect(),
    });
    Context::current_with_value(observer)
}

fn visible_headers<'name, Names>(headers: &HeaderMap, names: Names) -> JsonObject
where
    Names: IntoIterator<Item = &'name str>,
{
    let sensitive = SensitiveDataMasker::default();
    names
        .into_iter()
        .filter_map(|name| {
            let value = headers.get(name)?;
            let shown = if is_credential_header(&name.to_ascii_lowercase())
                || sensitive.is_sensitive_key(name, &[])
            {
                REDACTED
            } else {
                value.to_str().unwrap_or(REDACTED)
            };
            Some((name.to_owned(), Json::Text(shown.to_owned())))
        })
        .collect()
}

impl ProbeLog {
    fn arguments(&self, headers: &HeaderMap, body: &mut JsonObject) -> (Json, Option<JsonObject>) {
        let (input, selected) = match &self.operation {
            Operation::Embedding => ("input", None),
            Operation::Bedrock => {
                let signed = visible_headers(headers, headers.keys().map(HeaderName::as_str));
                return (Json::Object(body.clone()), Some(signed));
            }
            Operation::Chat => (
                "messages",
                Some(visible_headers(headers, ["Authorization"])),
            ),
            Operation::Text(supplied) => {
                let logged = if supplied.is_empty() {
                    visible_headers(headers, ["content-type", "Authorization"])
                } else {
                    let merged = visible_headers(headers, supplied.iter().map(String::as_str));
                    body.insert("extra_headers".to_owned(), Json::Object(merged.clone()));
                    merged
                };
                ("prompt", Some(logged))
            }
        };
        let extras: JsonObject = self
            .extra_body
            .iter()
            .filter_map(|name| body.shift_remove_entry(name))
            .collect();
        if !extras.is_empty() {
            body.insert("extra_body".to_owned(), Json::Object(extras));
        }
        (body.get(input).cloned().unwrap_or(Json::Null), selected)
    }
}

impl RequestObserver for ProbeLog {
    fn before_send(&self, url: &Url, headers: &HeaderMap, bytes: &[u8]) {
        // A credential exchange on another origin must never become the provider record.
        if Url::parse(&self.api_base).is_ok_and(|base| base.origin() != url.origin()) {
            return;
        }
        let Ok(mut body) = serde_json::from_slice::<JsonObject>(bytes) else {
            return;
        };
        let names = body.keys().cloned().collect::<Vec<_>>();
        if mask_extra_fields(&mut body, &names).is_err() {
            tracing::warn!("could not sanitize health probe body");
            return;
        }
        let (input, selected) = self.arguments(headers, &mut body);
        let base = if matches!(self.operation, Operation::Bedrock) {
            url.as_str()
        } else {
            &self.api_base
        };
        let event = PreCall {
            input,
            model: text(&body, "model").map(str::to_owned),
            additional_args: AdditionalArgs {
                api_base: Some(base.to_owned()),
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

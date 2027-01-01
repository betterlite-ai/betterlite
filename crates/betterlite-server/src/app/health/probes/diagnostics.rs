use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use betterlite_context::non_default_params::names::{
    EXTRA_BODY_PROVIDERS, is_openai_compatible_provider,
};
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::operation::text_completion::TextCompletionCallInput;
use betterlite_http::proxy::handoff::RequestObserver;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::masking::{
    mask_api_base, mask_extra_fields, masked_headers,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::request::is_credential_header;
use betterlite_openai::text_completion_execution::http::headers::Headers;
use betterlite_openai::text_completion_execution::{
    CompletionCallAnswer, CompletionExecutor, CompletionSend, failure::CompletionFailure,
    log::TracingCompletionLog,
};
use betterlite_openai::text_completion_transport::logging::{
    CompletionLogger, PostCallRecord, PreCallRecord, StreamDefaults,
};
use betterlite_provider::provider::Provider;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_server_management::health_check_entry::RawRequestRecord;
use opentelemetry::Context;
use secrecy::ExposeSecret as _;
use url::Url;

use crate::app::inference::router_calls::text_executors::ProviderCall;
use crate::state::ServerState;

mod arguments;

#[derive(Clone)]
pub(crate) struct ProbeLog {
    state: Arc<Mutex<LoggingState>>,
    base: String,
    headers: JsonObject,
    extra: JsonObject,
    keep_extra_body: bool,
}

enum Body {
    Sdk(JsonObject),
    Signed,
    Wire(Vec<(String, Option<Json>)>),
}

struct Capture {
    log: ProbeLog,
    body: Body,
    target: Option<Url>,
}

fn protected(headers: &Headers) -> JsonObject {
    headers
        .iter()
        .map(|(name, value)| visible(name, value.0.expose_secret()))
        .collect()
}

fn visible(name: &str, value: &str) -> (String, Json) {
    let lower = name.to_ascii_lowercase();
    let hidden = is_credential_header(&lower)
        || lower.contains("apikey")
        || SensitiveDataMasker::default().is_sensitive_key(name, &[]);
    let shown = if hidden { REDACTED } else { value };
    (name.to_owned(), Json::Text(shown.to_owned()))
}

pub(super) fn context(call: &ProviderCall<'_>, endpoint: Option<CompletionEndpoint>) -> Context {
    let Some(log) = &call.request.logging else {
        return Context::current();
    };
    let provider = Provider::slug(&call.row);
    let drops = &call.row.drop_policy.additional_drop_params;
    let keep_extra_body = endpoint.is_some()
        && (EXTRA_BODY_PROVIDERS.contains(&provider) || is_openai_compatible_provider(provider))
        && !drops.iter().any(|name| name == "extra_body");
    let mut probe = ProbeLog {
        state: Arc::clone(&log.state),
        base: call.row.api_base.clone(),
        headers: JsonObject::new(),
        extra: JsonObject::new(),
        keep_extra_body,
    };
    if endpoint == Some(CompletionEndpoint::Text) {
        return Context::current_with_value(probe);
    }
    let Ok(body) = arguments::resolve(&mut probe, call, provider, endpoint.is_some()) else {
        tracing::warn!("could not resolve health probe diagnostics");
        return Context::current();
    };
    // Only publish the resolved arguments once the provider call reaches the transport.
    let capture = Capture {
        target: Url::parse(&call.row.api_base).ok(),
        log: probe,
        body,
    };
    let observer: Arc<dyn RequestObserver> = Arc::new(capture);
    Context::current_with_value(observer)
}

impl ProbeLog {
    pub(crate) async fn send(
        mut self,
        execution: &CompletionExecutor,
        server: &ServerState,
        call: TextCompletionCallInput<'_>,
    ) -> Result<CompletionCallAnswer, CompletionFailure> {
        let settings = &server.config.sections.compatible_provider_settings;
        let deployment = &call.deployment;
        let request = execution
            .text_transport(deployment, call.request, false, &settings.agent_hosts)
            .await?;
        // CompletionExecutor passes merged header secrets beside the SDK request.
        self.extra = protected(&request.headers);
        execution
            .send(CompletionSend {
                deployment,
                request,
                streamed: false,
                redactor: &server.executor.redactor,
                logger: &mut self,
            })
            .await
    }

    fn record(
        &self,
        base: &str,
        mut body: JsonObject,
        headers: &JsonObject,
    ) -> Result<(), ResponseRewriteError> {
        if self.keep_extra_body {
            body.entry("extra_body".to_owned())
                .or_insert_with(|| Json::Object(JsonObject::new()));
        }
        let names = body.keys().cloned().collect::<Vec<_>>();
        mask_extra_fields(&mut body, &names)?;
        if !self.extra.is_empty() {
            body.insert("extra_headers".to_owned(), Json::Object(self.extra.clone()));
        }
        let record = RawRequestRecord {
            raw_request_api_base: Some(mask_api_base(base)),
            raw_request_body: Some(Json::Object(body)),
            raw_request_headers: Some(Json::Object(masked_headers(headers, false))),
            error: None,
        };
        let value = transcode(&record)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .model_call_details
            .insert("raw_request_typed_dict".to_owned(), value);
        Ok(())
    }
}

impl CompletionLogger for ProbeLog {
    fn pre_call(&mut self, record: PreCallRecord) -> Result<(), PrePostError> {
        let mut defaults = JsonObject::from([visible("content-type", "application/json")]);
        if record.api_key.is_some() {
            defaults.insert("Authorization".to_owned(), Json::Text(REDACTED.to_owned()));
        }
        let headers = if self.extra.is_empty() {
            &defaults
        } else {
            &self.extra
        };
        let base = record.api_base.as_deref().unwrap_or_default();
        transcode(&record.complete_input_dict)
            .and_then(|body| self.record(base, body, headers))
            .map_err(|error| PrePostError::BodyMasking {
                message: error.to_string(),
            })
    }

    fn post_call(&mut self, record: PostCallRecord) {
        TracingCompletionLog.post_call(record);
    }

    fn stream_defaults(&self) -> StreamDefaults {
        TracingCompletionLog.stream_defaults()
    }
}

impl RequestObserver for Capture {
    fn before_send(&self, url: &Url, headers: &HeaderMap, bytes: &[u8]) {
        let log = &self.log;
        // A credential exchange on another origin must never become the provider record.
        if let Some(base) = &self.target
            && base.origin() != url.origin()
        {
            return;
        }
        let result = match &self.body {
            Body::Sdk(body) => log.record(&log.base, body.clone(), &log.headers),
            Body::Signed => {
                let Ok(body) = serde_json::from_slice(bytes) else {
                    return;
                };
                let signed = headers
                    .iter()
                    .map(|(name, value)| visible(name.as_str(), value.to_str().unwrap_or(REDACTED)))
                    .collect();
                log.record(url.as_str(), body, &signed)
            }
            Body::Wire(overrides) => {
                let Ok(mut body) = serde_json::from_slice(bytes) else {
                    return;
                };
                restore_options(&mut body, overrides);
                log.record(&log.base, body, &log.headers)
            }
        };
        if result.is_err() {
            tracing::warn!("could not sanitize health probe request");
        }
    }
}

fn restore_options(body: &mut JsonObject, overrides: &[(String, Option<Json>)]) {
    let mut options = JsonObject::new();
    for (name, initial) in overrides {
        if let Some(value) = body.shift_remove(name) {
            options.insert(name.clone(), value);
            if let Some(original) = initial {
                body.insert(name.clone(), original.clone());
            }
        }
    }
    if !options.is_empty() {
        body.insert("extra_body".to_owned(), Json::Object(options));
    }
}

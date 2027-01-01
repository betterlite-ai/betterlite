use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::operation::text_completion::{ChatCallAnswer, TextCompletionCallInput};
use betterlite_http::proxy::handoff::RequestObserver;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::masking::{
    mask_api_base, mask_extra_fields, masked_headers,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::request::is_credential_header;
use betterlite_openai::text_completion_execution::http::headers::Headers;
use betterlite_openai::text_completion_execution::{
    CompletionCallAnswer, CompletionExecutor, CompletionSend, failure::CompletionFailure,
    log::TracingCompletionLog,
};
use betterlite_openai::text_completion_transport::logging::{
    CompletionLogger, PostCallRecord, PreCallRecord, StreamDefaults,
};
use betterlite_provider::provider::{Provider, embedding::Adapter};
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_server_management::health_check_entry::RawRequestRecord;
use opentelemetry::Context;
use secrecy::ExposeSecret as _;
use url::Url;

use super::{ProviderCall, ServerState};
use crate::api::responses_routes::handler::retain_log_headers;

mod headers;

#[derive(Clone)]
pub(crate) struct ProbeLog {
    state: Arc<Mutex<LoggingState>>,
    base: String,
    headers: JsonObject,
    extra: JsonObject,
    extra_body: Option<Vec<String>>,
    target: Option<Url>,
    body: Body,
}

#[derive(Clone, Copy)]
enum Body {
    Chat,
    DefaultEncoding,
    Signed,
    Wire,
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
    let native = endpoint == Some(CompletionEndpoint::Text);
    let extra_body = call
        .fields
        .get("extra_body")
        .and_then(JsonValue::as_object)
        .filter(|_| native || matches!(provider, "openai" | "azure"))
        .map(|extra| extra.keys().cloned().collect());
    let mut probe = ProbeLog {
        state: Arc::clone(&log.state),
        base: call.row.api_base.clone(),
        headers: JsonObject::new(),
        extra: JsonObject::new(),
        extra_body,
        target: Url::parse(&call.row.api_base).ok(),
        body: Body::Wire,
    };
    if native {
        return Context::current_with_value(probe);
    }
    let bridged = endpoint.is_some();
    let Ok(extra) = headers::extra(call, provider, bridged) else {
        tracing::warn!("could not resolve health probe headers");
        return Context::current();
    };
    probe.extra = extra;
    probe.configure(call, provider, bridged);
    let observer: Arc<dyn RequestObserver> = Arc::new(probe);
    Context::current_with_value(observer)
}

impl ProbeLog {
    fn configure(&mut self, call: &ProviderCall<'_>, provider: &str, bridged: bool) {
        if provider == "azure" {
            self.headers = headers::azure(call, bridged);
        } else if bridged {
            self.headers
                .insert("Authorization".to_owned(), Json::Text(REDACTED.to_owned()));
        }
        if bridged && matches!(provider, "openai" | "azure") {
            self.body = Body::Chat;
        } else if !bridged && provider == "azure" {
            self.base.clear();
            // Azure inserts base64 only at the HTTP layer, after the SDK pre-call record.
            let encoding = call.fields.get("encoding_format");
            if encoding.is_none_or(JsonValue::is_null) {
                self.body = Body::DefaultEncoding;
            }
        } else if !bridged
            && let Some((Adapter::Bedrock, _)) =
                Adapter::select(&call.row, &call.server.executor.model_cost)
        {
            self.body = Body::Signed;
        }
    }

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
        // Native text already has SDK arguments. HTTP flattens extensions into the sent body.
        if let Some(keys) = &self.extra_body
            && !body.contains_key("extra_body")
        {
            let extra = keys
                .iter()
                .filter_map(|name| body.shift_remove_entry(name))
                .collect();
            body.insert("extra_body".to_owned(), Json::Object(extra));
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

impl RequestObserver for ProbeLog {
    fn before_send(&self, url: &Url, headers: &HeaderMap, bytes: &[u8]) {
        // A credential exchange on another origin must never become the provider record.
        if let Some(base) = &self.target
            && base.origin() != url.origin()
        {
            return;
        }
        let Ok(mut body) = serde_json::from_slice::<JsonObject>(bytes) else {
            return;
        };
        match self.body {
            Body::Chat if body.get("stream") == Some(&Json::Bool(false)) => {
                body.shift_remove("stream");
            }
            Body::DefaultEncoding => {
                body.shift_remove("encoding_format");
            }
            Body::Chat | Body::Signed | Body::Wire => {}
        }
        let result = if matches!(self.body, Body::Signed) {
            let signed = headers
                .iter()
                .map(|(name, value)| visible(name.as_str(), value.to_str().unwrap_or(REDACTED)))
                .collect();
            self.record(url.as_str(), body, &signed)
        } else {
            self.record(&self.base, body, &self.headers)
        };
        if result.is_err() {
            tracing::warn!("could not sanitize health probe request");
        }
    }
}

// A direct completion has no HTTP TextStep to keep the chat reply's original headers.
#[derive(Clone, Default)]
pub(super) struct ChatHeaders(pub(super) Arc<Mutex<Option<Json>>>);

pub(crate) fn capture_chat(answer: &ChatCallAnswer) {
    let context = Context::current();
    if let Some(slot) = context.get::<ChatHeaders>()
        && let ChatCallAnswer::Buffered(result) = answer
    {
        let mut raw = flatten_headers(&result.upstream_headers);
        retain_log_headers(&mut raw);
        let entries = raw
            .into_iter()
            .map(|(name, value)| (name, Json::Text(value)));
        *slot.0.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Json::Object(entries.collect()));
    }
}

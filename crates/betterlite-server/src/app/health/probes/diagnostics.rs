use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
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

use crate::app::inference::router_calls::text_executors::ProviderCall;
use crate::state::ServerState;

#[derive(Clone)]
pub(crate) struct ProbeLog {
    state: Arc<Mutex<LoggingState>>,
    base: String,
    operation: Operation,
    extra: JsonObject,
    overrides: Vec<(String, Option<Json>)>,
}

#[derive(Clone, Copy)]
enum Operation {
    Embedding,
    Azure(bool),
    Bedrock,
    Chat,
    Text,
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
    let args = &call.request.args;
    let adapter = || Adapter::select(&call.row, &call.server.executor.model_cost);
    let operation = match endpoint {
        Some(CompletionEndpoint::Text) => Operation::Text,
        Some(CompletionEndpoint::Chat) => Operation::Chat,
        None if Provider::slug(&call.row) == "azure" => {
            Operation::Azure(args.contains_key("azure_ad_token"))
        }
        None if matches!(adapter(), Some((Adapter::Bedrock, _))) => Operation::Bedrock,
        None => Operation::Embedding,
    };
    let object = |key: &str| call.fields.get(key)?.as_object();
    let extra = ["headers", "extra_headers"]
        .into_iter()
        .filter_map(object)
        .flatten()
        .filter_map(|(name, value)| Some(visible(name, value.as_str()?)))
        .collect();
    let mut probe = ProbeLog {
        state: Arc::clone(&log.state),
        base: call.row.api_base.clone(),
        operation,
        extra,
        overrides: Vec::new(),
    };
    if matches!(operation, Operation::Text) {
        return Context::current_with_value(probe);
    }
    for (key, _) in object("extra_body").into_iter().flatten() {
        let initial = call.fields.get(key).and_then(|_| args.get(key));
        probe.overrides.push((key.clone(), initial.cloned()));
    }
    let observer: Arc<dyn RequestObserver> = Arc::new(probe);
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
        self.extra = request
            .headers
            .iter()
            .map(|(name, value)| visible(name, value.0.expose_secret()))
            .collect();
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
        let mut options = JsonObject::new();
        for (name, initial) in &self.overrides {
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
        if Url::parse(&self.base).is_ok_and(|base| base.origin() != url.origin()) {
            return;
        }
        let Ok(body) = serde_json::from_slice::<JsonObject>(bytes) else {
            return;
        };
        let mut base = self.base.as_str();
        let selected = match self.operation {
            Operation::Bedrock => {
                base = url.as_str();
                headers
                    .iter()
                    .map(|(name, value)| visible(name.as_str(), value.to_str().unwrap_or(REDACTED)))
                    .collect()
            }
            Operation::Azure(given) => {
                base = "";
                let mut token = visible("azure_ad_token", REDACTED);
                if !given && !headers.contains_key("authorization") {
                    token.1 = Json::Null;
                }
                JsonObject::from([visible("api_key", REDACTED), token])
            }
            Operation::Chat => JsonObject::from([visible("Authorization", REDACTED)]),
            Operation::Embedding | Operation::Text => JsonObject::new(),
        };
        if self.record(base, body, &selected).is_err() {
            tracing::warn!("could not sanitize health probe request");
        }
    }
}

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::operation::text_completion::ChatCallAnswer;
use betterlite_http::proxy::handoff::RequestObserver;
use betterlite_logging::logging_pre_post::masking::{mask_api_base, mask_extra_fields};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::request::is_credential_header;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::{error::CallError, state::LoggingHandle, target::CallTarget};
use betterlite_server_management::health_check_entry::RawRequestRecord;
use opentelemetry::{Context, context::FutureExt as _};
use url::Url;

use crate::api::responses_routes::handler::retain_log_headers;
use crate::app::inference::completion_target::targets::Attempt;

pub(crate) struct ChatProbe(pub(crate) Arc<dyn CallTarget>);

#[async_trait]
impl CallTarget for ChatProbe {
    fn name(&self) -> &str {
        self.0.name()
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.invoke(request, logging, Attempt::Call).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.invoke(request, logging, Attempt::Retry).await
    }
}

impl ChatProbe {
    async fn invoke(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let observer = context(logging, text(&request, "api_base"));
        let call = match attempt {
            Attempt::Call => self.0.call(request, logging),
            Attempt::Retry => self.0.retry(request, logging),
        };
        call.with_context(observer).await
    }
}

struct ProbeLog {
    state: Arc<Mutex<LoggingState>>,
    target: Option<Url>,
}

pub(super) fn context(logging: Option<&LoggingHandle>, base: Option<&str>) -> Context {
    let Some(log) = logging else {
        return Context::current();
    };
    let observer: Arc<dyn RequestObserver> = Arc::new(ProbeLog {
        state: Arc::clone(&log.state),
        target: base.and_then(|url| Url::parse(url).ok()),
    });
    Context::current_with_value(observer)
}

fn protected(headers: &HeaderMap) -> JsonObject {
    let masker = SensitiveDataMasker::with_patterns(["passwd", "signature"], Vec::<String>::new());
    flatten_headers(headers)
        .into_iter()
        .map(|(name, value)| {
            // HTTP also uses compact spellings such as X-ApiKey and X-AuthToken.
            let hidden = is_credential_header(&name)
                || masker
                    .sensitive_patterns
                    .iter()
                    .any(|part| name.contains(part));
            let shown = if hidden { REDACTED.to_owned() } else { value };
            (name, Json::Text(shown))
        })
        .collect()
}

impl ProbeLog {
    fn record(
        &self,
        url: &Url,
        headers: &HeaderMap,
        mut body: JsonObject,
    ) -> Result<(), ResponseRewriteError> {
        let names = body.keys().cloned().collect::<Vec<_>>();
        mask_extra_fields(&mut body, &names)?;
        let record = RawRequestRecord {
            raw_request_api_base: Some(mask_api_base(url.as_str())),
            raw_request_body: Some(Json::Object(body)),
            raw_request_headers: Some(Json::Object(protected(headers))),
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

impl RequestObserver for ProbeLog {
    fn before_send(&self, url: &Url, headers: &HeaderMap, body: &[u8]) {
        // A credential exchange on another origin must never become the provider record.
        if let Some(base) = &self.target
            && base.origin() != url.origin()
        {
            return;
        }
        let Ok(payload) = serde_json::from_slice(body) else {
            return;
        };
        if self.record(url, headers, payload).is_err() {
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

use std::error::Error;
use std::time::Duration;

use betterlite_core::api::file_http_content::service::ClientSource;
use betterlite_core::api::rerank_provider_plan::dispatch::{
    SendRequest, provider_failure, value_failure,
};
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset, Utc};

use crate::api::rerank_contracts::{BaseRerankConfig, RerankLogging};
use crate::api::rerank_http::error::RerankHttpError;
use crate::api::rerank_http::rerank as rerank_http;
use crate::api::rerank_http::{RerankCall as HttpCall, RerankDeps};

// B1079 hands the send step no client, so the caller supplies its shared one.
struct Direct(ProxiedClient);

impl ClientSource for Direct {
    type Client = ProxiedClient;

    #[cfg_attr(test, mutants::skip)]
    fn client(&self) -> Result<Self::Client, ClientError> {
        Ok(self.0.clone())
    }
}

// The rerank call registers no callbacks of its own, so a log record goes nowhere.
struct Sink;

impl LogSink for Sink {
    #[cfg_attr(test, mutants::skip)]
    fn emit(&self, _record: LogRecord) {}
}

struct HttpState<'visit> {
    source: &'visit Direct,
    redactor: &'visit Redactor,
    now: DateTime<FixedOffset>,
}

// LiteLLM's arerank performs the HTTP call through B1079's provider operations.
#[cfg_attr(test, mutants::skip)]
pub async fn send_via<C>(
    config: &C,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
    client: &ProxiedClient,
    redactor: &Redactor,
) -> Result<RerankResponse, Box<RawException>>
where
    C: BaseRerankConfig,
{
    let source = Direct(client.clone());
    let http = HttpState {
        source: &source,
        redactor,
        now: Utc::now().fixed_offset(),
    };
    let mut http_logging = RerankLogging::default();
    let call = HttpCall {
        model: request.model,
        optional_params: request.optional_params,
        api_base: request.api_base,
        api_key: request.api_key,
        litellm_params: Some(request.litellm_params),
        headers: Some(request.headers),
        timeout: timeout_seconds(request.timeout_seconds),
        is_async: Json::Bool(request.is_async),
        model_response: RerankResponse::default(),
        logging: &mut http_logging,
    };
    let sink = Sink;
    let env = prepost_env(&sink, http.redactor, http.now);
    let mut log = LogContext {
        state: logging,
        env: &env,
    };
    let deps = RerankDeps {
        config,
        source: http.source,
        supplied: None,
    };
    match rerank_http(call, deps, &mut log).await {
        Ok(response) => Ok(response),
        Err(error) => Err(http_failure(error, request.model, request.provider)),
    }
}

#[cfg_attr(test, mutants::skip)]
fn prepost_env<'visit>(
    sink: &'visit Sink,
    redactor: &'visit Redactor,
    now: DateTime<FixedOffset>,
) -> PrePostEnv<'visit> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now,
    }
}

#[cfg_attr(test, mutants::skip)]
fn http_failure<Failure>(
    error: RerankHttpError<Failure>,
    model: &str,
    provider: &str,
) -> Box<RawException>
where
    Failure: Error + Send + Sync + 'static,
{
    match error {
        RerankHttpError::Provider(raised) => Box::new(provider_failure(
            raised.status_code,
            &raised.message,
            model,
            provider,
            "BaseLLMException",
        )),
        other @ (RerankHttpError::Config(_)
        | RerankHttpError::Client(_)
        | RerankHttpError::Logging(_)
        | RerankHttpError::RequestUrl { .. }
        | RerankHttpError::HeaderName { .. }
        | RerankHttpError::HeaderValue { .. }) => {
            Box::new(value_failure(&other.to_string(), model, provider))
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn timeout_seconds(value: Option<f64>) -> Option<Duration> {
    match value {
        Some(seconds) if seconds.is_finite() && seconds >= 0.0_f64 => {
            Duration::try_from_secs_f64(seconds).ok()
        }
        Some(_) | None => None,
    }
}

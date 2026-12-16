mod tests;

use betterlite_bedrock::bedrock_settings::ErrorHeaders;
use betterlite_bedrock::moonshot::{Catalog, Config, PROVIDER, reply, transform_request};
use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_choices::reply::ResponseReply;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::compatible_wire::LogInput;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_prompts::arguments::json::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{Event, Level, Subscriber, subscriber::with_default};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use uuid::Uuid;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Request {
        model: String,
        messages: Vec<ChatMessage>,
        options: Object,
    },
    Map {
        model: String,
        requested: Object,
        options: Object,
    },
    Supported {
        model: String,
    },
    Reply {
        body: String,
    },
    Error {
        status: u16,
        message: String,
        headers: Headers,
    },
}

struct Warnings(Arc<AtomicBool>);

impl<Inner: Subscriber> Layer<Inner> for Warnings {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let meta = event.metadata();
        if *meta.level() == Level::WARN && meta.target().ends_with("moonshot") {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

fn request(
    model: &str,
    messages: &[ChatMessage],
    options: &Object,
    catalog: &Catalog<'_>,
) -> HelperResult {
    let warned = Arc::new(AtomicBool::new(false));
    let subscriber = tracing_subscriber::registry().with(Warnings(Arc::clone(&warned)));
    let input = ChatContent {
        model,
        messages,
        optional_params: options,
        provider: Some(PROVIDER),
        api_base: None,
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &BTreeMap::<String, String>::new(),
        downloads: &RefuseDownloads,
    };
    let body = with_default(subscriber, || {
        transform_request(catalog, &input, Mode::Sync)
    })
    .or_value_error()?;
    Ok(json!({"provider":PROVIDER,"body":body,"warned":warned.load(Ordering::Relaxed)}))
}

fn logging_state(redactor: &Redactor) -> Result<LoggingState, Box<HelperError>> {
    let init = serde_json::from_str(
        r#"{"model":"kimi","call_type":"completion","start_time":"2026-01-01T00:00:00Z","function_id":"fn","litellm_call_id":"seed","litellm_trace_id":"fixed"}"#,
    )?;
    let correlation = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        correlation,
        redactor,
        || String::from("fixed"),
        Duration::default,
    )
    .or_value_error()
}

fn buffered(body: &str) -> HelperResult {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_value_error()?;
    let mut state = logging_state(&redactor)?;
    let env = PrePostEnv {
        now: state.start_time,
        log: &TracingSink,
        redactor: &redactor,
        decision: Decision {
            content: false,
            key_info: false,
        },
        globals: GlobalFlags::default(),
        debug: DebugSettings::default(),
        sentry: None,
        logger_fn: None,
        input_callbacks: &[],
    };
    let input = LogInput {
        messages: Json::List(Vec::new()),
        data: RawBody::Object(IndexMap::new()),
    };
    let response = ResponseReply {
        body: body.as_bytes(),
        headers: &Headers::new(),
        status: 200,
    };
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let answer =
        reply::transform_response(&response, &mut log, input, Uuid::nil).or_value_error()?;
    Ok(serde_json::to_value(answer)?)
}

fn error_response(status: u16, message: &str, headers: &Headers) -> HelperResult {
    let pairs = ErrorHeaders::Http(headers.clone().into_iter().collect());
    let failure = Config::ERROR_CLASS(message.to_owned(), status, pairs).or_value_error()?;
    let returned: Headers = failure.response_headers.into_iter().collect();
    Ok(json!({
        "headers": returned,
        "status": failure.error.status_code,
        "message": failure.error.message,
        "synthesized": failure.error.status_code_is_synthesized,
    }))
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let config = Config::default();
        let models = BundledCatalog::default().get();
        let openai = CatalogCapabilities {
            chat_models: BTreeSet::from(["gpt-4".to_owned()]),
            text_models: BTreeSet::new(),
        };
        let catalog = Catalog {
            models: &models,
            openai: &openai,
        };
        match input {
            Input::Request {
                model,
                messages,
                options,
            } => request(model, messages, options, &catalog),
            Input::Map {
                model,
                requested,
                options,
            } => {
                let mut mapped = options.clone();
                config.map_params(model, requested, &mut mapped, &catalog);
                Ok(serde_json::to_value(mapped)?)
            }
            Input::Supported { model } => Ok(serde_json::to_value(
                config.supported_params(model, &openai),
            )?),
            Input::Reply { body } => buffered(body),
            Input::Error {
                status,
                message,
                headers,
            } => error_response(*status, message, headers),
        }
    }
}

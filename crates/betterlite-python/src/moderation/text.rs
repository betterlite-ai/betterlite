use self::stream::{Reader, collect_stream, refused};
use super::convert::{
    ConvertError, NativeTextErrorPayload, TextArguments, TextCallWire, chat_messages,
    completion_request,
};
use super::error::{
    CallFacts, CallFailure, Raised, RawSource, convert_failure, provider_failure, raised,
};
use super::session::{DeploymentFacts, TextSession, declared, secret_text};
use crate::completion::setup::global_credentials;
use betterlite_config::api::responses_stream_primitives::loads_stream_duration_settings;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::call_helpers::drop_params::{drop_params_env_flag, normalize_drop_params};
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::text_completion_execution::failure::PreparationError;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_execution::request::prepared::PreparedText;
use betterlite_openai::text_completion_execution::request::{LISTS, check_size};
use betterlite_openai::text_completion_execution::{CompletionCallAnswer, CompletionSend, http};
use betterlite_openai::text_completion_request::{CompletionPrompt, PromptRefusal};
use betterlite_openai::text_completion_response::CompletionResponse;
use secrecy::SecretString;
use serde::Serialize;
use std::fmt::Display;
use std::time::{Duration, Instant};

mod stream;
mod tests;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum TextAnswer {
    Text {
        response: Box<CompletionResponse>,
    },
    Chunks {
        chunks: Vec<String>,
        model: String,
        provider: String,
        error: Option<Box<NativeTextErrorPayload>>,
    },
    Chat {
        messages: Vec<Json>,
    },
    #[serde(skip)]
    Pending(Box<(ChatDeployment, PreparedText)>),
}

pub(crate) struct StreamBudget {
    chunks: usize,
    bytes: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("the text stream exceeds the buffer limit of 4096 chunks or 16 MiB")]
pub(crate) struct StreamLimit;

impl Default for StreamBudget {
    fn default() -> Self {
        Self {
            chunks: 4096,
            bytes: TransportLimits::DEFAULT.body_bytes,
        }
    }
}

impl StreamBudget {
    pub(crate) fn charge(&mut self, bytes: usize) -> Result<(), StreamLimit> {
        self.chunks = self.chunks.checked_sub(1).ok_or(StreamLimit)?;
        self.bytes = self.bytes.checked_sub(bytes).ok_or(StreamLimit)?;
        Ok(())
    }
}

pub(crate) fn global_drop(session: &TextSession, setting: Option<&Json>) -> bool {
    normalize_drop_params(setting).unwrap_or_else(|| {
        let value = session.environment.get("LITELLM_DROP_PARAMS");
        drop_params_env_flag(value.map(String::as_str)).enabled
    })
}

pub(crate) async fn call(
    session: &TextSession,
    wire: TextCallWire,
) -> Result<TextAnswer, CallFailure> {
    let TextCallWire {
        mut arguments,
        settings,
    } = wire;
    let bytes = |value: &Json| as_text(value).map_or(usize::MAX, str::len);
    for name in LISTS {
        if let Some(Json::List(items)) = arguments.extra.get(name)
            && let Err(error) = check_size(name, items.iter().map(bytes))
        {
            let model = arguments.model;
            return Err(raised(Raised::BadRequest, error.message, model, None));
        }
    }
    let globals = global_credentials(&settings);
    arguments.global_drop_params = settings.drop_params;
    let default_key = secret_text(settings.api_key.as_ref())
        .or_else(|| secret_text(settings.openai_key.as_ref()));
    prepare(session, arguments, &globals, default_key, false).await
}

pub(crate) async fn prepare(
    session: &TextSession,
    arguments: TextArguments,
    globals: &GlobalCredentials,
    default_key: Option<SecretString>,
    routed: bool,
) -> Result<TextAnswer, CallFailure> {
    let api_key = secret_text(arguments.api_key.as_ref()).or(default_key);
    let requested = arguments.model.as_deref().unwrap_or_default();
    let resolved = session.resolve(requested, &arguments, api_key.as_ref(), globals)?;
    let provider = resolved.provider.slug().to_owned();
    let stripped = resolved.model.strip_prefix(&format!("{provider}/"));
    let model = stripped.map_or_else(|| resolved.model.clone(), str::to_owned);
    let facts = CallFacts {
        model: &model,
        provider: &provider,
    };
    // main.py's prompt dispatch refuses a value it cannot read as one user message before any provider runs
    let completion =
        CompletionPrompt::from(serde_json::to_value(&arguments.prompt).unwrap_or_default());
    if matches!(completion.refusal(), Some(PromptRefusal::Unmapped)) {
        return Err(convert_failure(&ConvertError::Prompt, &facts));
    }
    let declared_facts = DeploymentFacts {
        resolved: &resolved,
        arguments: &arguments,
        model: &model,
        provider: &provider,
        api_key,
        globals,
    };
    let listed = declared(&declared_facts);
    let mut deployment = session.resolved(&listed, &model, &provider, declared_facts.globals)?;
    if !routed {
        deployment.global_drop_params = global_drop(session, arguments.global_drop_params.as_ref());
    }
    answer_for(session, &deployment, arguments, &facts, routed).await
}

// main.py's completion entry answers a mock itself, and sends everything else to the endpoint the deployment names
async fn answer_for(
    session: &TextSession,
    deployment: &ChatDeployment,
    mut arguments: TextArguments,
    facts: &CallFacts<'_>,
    routed: bool,
) -> Result<TextAnswer, CallFailure> {
    // text.py marks an atext_completion call, since its iterator maps failures differently
    let asynchronous = matches!(
        arguments.extra.shift_remove("acompletion"),
        Some(Json::Bool(true))
    );
    // a mock entry answers before any provider runs, and the SDK completion entry on the chat path applies it
    let answered = ["mock_response", "mock_tool_calls", "mock_timeout"]
        .iter()
        .filter_map(|name| arguments.extra.get(*name))
        .any(|value| !matches!(value, Json::Null));
    let executor = &session.executor;
    if answered || executor.endpoint(deployment) == CompletionEndpoint::Chat {
        return chat_messages(&arguments, answered, facts.provider)
            .map(|messages| TextAnswer::Chat { messages })
            .map_err(|error| convert_failure(&error, facts));
    }
    let mut request =
        completion_request(&arguments).map_err(|error| convert_failure(&error, facts))?;
    request.scoped_headers = arguments.scoped_headers;
    request.extra_headers = arguments.extra_headers;
    let streamed = arguments.stream == Some(true);
    let options = (streamed, routed.then_some(&arguments.provider_options));
    let prepared = executor.prepare_text(deployment, &request, &session.agent_hosts, options);
    let transport = prepared.await.map_err(|failure| {
        if let PreparationError::Request(error) = failure {
            return provider_failure(&RawSource::Completion(&error), facts, &session.redactor);
        }
        let model = Some(facts.model.to_owned());
        let tag = Some(facts.provider.to_owned());
        raised(Raised::UnsupportedParams, failure.to_string(), model, tag)
    })?;
    let requested = arguments.model.unwrap_or_default();
    if routed && streamed {
        let mut selected = deployment.clone();
        // the router reports a failed stream under the selected deployment's own model
        selected.litellm_model = requested;
        return Ok(TextAnswer::Pending(Box::new((selected, transport))));
    }
    // main.py's sync wrapper names the inner model and provider, its async iterator the caller's model and openai
    let (model, provider) = match (asynchronous, facts.provider) {
        (true, _) => (requested, "openai"),
        (false, "openai") => (format!("text-completion-openai/{}", facts.model), "openai"),
        (false, provider) => (requested, provider),
    };
    let named = CallFacts {
        model: &model,
        provider,
    };
    sent_text(
        session,
        deployment,
        transport,
        (facts, &named, asynchronous),
    )
    .await
}

async fn sent_text(
    session: &TextSession,
    deployment: &ChatDeployment,
    transport: PreparedText,
    names: (&CallFacts<'_>, &CallFacts<'_>, bool),
) -> Result<TextAnswer, CallFailure> {
    let flag = transport.request.optional_params.get("stream");
    if flag.is_some_and(|value| value.as_bool() == Some(true)) {
        return streamed_text(session, deployment, transport, names).await;
    }
    let (facts, redactor) = (names.0, &session.redactor);
    let call = CompletionSend {
        deployment,
        streamed: false,
        request: transport,
        redactor,
        logger: &mut TracingCompletionLog,
    };
    match session.executor.send(call).await {
        Ok(CompletionCallAnswer::Buffered(buffered)) => Ok(TextAnswer::Text {
            response: buffered.response,
        }),
        Ok(CompletionCallAnswer::Streamed(_)) => {
            Err(internal_failure(&"a buffered call streamed", facts))
        }
        Err(failure) => Err(provider_failure(
            &RawSource::Completion(&failure),
            facts,
            redactor,
        )),
    }
}

async fn streamed_text(
    session: &TextSession,
    deployment: &ChatDeployment,
    mut transport: PreparedText,
    (facts, named, asynchronous): (&CallFacts<'_>, &CallFacts<'_>, bool),
) -> Result<TextAnswer, CallFailure> {
    let redactor = &session.redactor;
    let settings = loads_stream_duration_settings(&session.environment)
        .map_err(|error| internal_failure(&error, facts))?;
    let deadline = Duration::try_from_secs_f64(transport.request.timeout).unwrap_or(Duration::MAX);
    // the sync and async SDK clients name themselves in a refused keyword and map a failed send apart
    transport.request.acompletion = asynchronous;
    let call = CompletionSend {
        deployment,
        streamed: true,
        request: transport,
        redactor,
        logger: &mut TracingCompletionLog,
    };
    let pending = http::prepare_stream(&session.executor, call)
        .map_err(|failure| refused(failure, facts, redactor))?;
    // the SDK client and create() run inside the handler's generator, so they fail on the first read
    let (chunks, failed) = match pending.await {
        Ok(stream) => {
            let reader = Reader {
                started: Instant::now(),
                deadline,
                longest: settings.max_streaming_duration_seconds,
                named,
                redactor,
            };
            collect_stream(stream, facts, &reader).await?
        }
        Err(failure) => (Vec::new(), Some(refused(failure, named, redactor))),
    };
    Ok(TextAnswer::Chunks {
        chunks,
        model: named.model.to_owned(),
        provider: named.provider.to_owned(),
        error: failed.map(|failure| Box::new(NativeTextErrorPayload::from_class(&failure.0))),
    })
}

fn internal_failure<Source>(source: &Source, facts: &CallFacts<'_>) -> CallFailure
where
    Source: Display,
{
    raised(
        Raised::InternalServer,
        source.to_string(),
        Some(facts.model.to_owned()),
        Some(facts.provider.to_owned()),
    )
}

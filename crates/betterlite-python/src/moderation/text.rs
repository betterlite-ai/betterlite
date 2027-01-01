use self::stream::Reader;
use super::convert::{
    ConvertError, NativeTextErrorPayload, TextArguments, TextCallWire, chat_messages,
    completion_request,
};
use super::error::{
    CallFacts, CallFailure, Raised, RawSource, convert_failure, provider_failure, raised,
};
use super::session::{DeploymentFacts, TextSession, declared, secret_text};
use crate::completion::setup::global_credentials;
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
use betterlite_openai::text_completion_execution::{CompletionCallAnswer, CompletionSend};
use betterlite_openai::text_completion_request::{CompletionPrompt, PromptRefusal};
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use secrecy::SecretString;
use serde::Serialize;
use std::fmt::Display;

pub(crate) mod stream;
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
    mut arguments: TextArguments,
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
    deployment.litellm_model = arguments.model.take().unwrap_or_default();
    answer_for(session, &deployment, arguments, &facts, routed).await
}

// main.py's completion entry answers a mock itself, and sends everything else to the endpoint the deployment names
async fn answer_for(
    session: &TextSession,
    deployment: &ChatDeployment,
    arguments: TextArguments,
    facts: &CallFacts<'_>,
    routed: bool,
) -> Result<TextAnswer, CallFailure> {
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
    let mut transport = prepared.await.map_err(|failure| {
        if let PreparationError::Request(error) = failure {
            return provider_failure(&RawSource::Completion(&error), facts, &session.redactor);
        }
        let model = Some(facts.model.to_owned());
        let tag = Some(facts.provider.to_owned());
        raised(Raised::UnsupportedParams, failure.to_string(), model, tag)
    })?;
    let stream = transport.request.optional_params.get("stream");
    let pending_stream = if routed {
        streamed
    } else {
        stream.is_some_and(|value| value.as_bool() == Some(true))
    };
    if pending_stream {
        transport.request.acompletion = arguments.acompletion;
        let pending = Box::new((deployment.clone(), transport));
        return Ok(TextAnswer::Pending(pending));
    }
    sent_text(session, deployment, transport, facts).await
}

async fn sent_text(
    session: &TextSession,
    deployment: &ChatDeployment,
    transport: PreparedText,
    facts: &CallFacts<'_>,
) -> Result<TextAnswer, CallFailure> {
    let redactor = &session.redactor;
    let mut logger = TracingCompletionLog;
    let answer = session
        .executor
        .send(CompletionSend {
            deployment,
            streamed: false,
            request: transport,
            redactor,
            logger: &mut logger,
        })
        .await
        .map_err(|failure| provider_failure(&RawSource::Completion(&failure), facts, redactor))?;
    match answer {
        CompletionCallAnswer::Buffered(buffered) => Ok(TextAnswer::Text {
            response: buffered.response,
        }),
        CompletionCallAnswer::Streamed(_) => {
            Err(internal_failure(&"a buffered call streamed", facts))
        }
    }
}

pub(crate) async fn collect_stream(mut reader: Reader) -> TextAnswer {
    let mut chunks = Vec::new();
    let error = loop {
        match reader.next_text().await {
            Ok(Some(chunk)) => chunks.push(chunk),
            Ok(None) => break None,
            Err(error) => break Some(error),
        }
    };
    TextAnswer::Chunks {
        chunks,
        model: reader.model,
        provider: reader.provider,
        error,
    }
}

#[derive(Default)]
struct Output {
    budget: StreamBudget,
    finish: Option<StreamChunk>,
}

impl Output {
    fn push(
        &mut self,
        chunk: StreamChunk,
        include_usage: bool,
        facts: &CallFacts<'_>,
    ) -> Result<Option<StreamChunk>, CallFailure> {
        let bytes =
            serde_json::to_vec(&chunk).map_err(|source| internal_failure(&source, facts))?;
        self.budget
            .charge(bytes.len())
            .map_err(|limit| internal_failure(&limit, facts))?;
        if chunk.choices.is_empty() {
            if let Some(usage) = chunk.usage
                && let Some(last) = &mut self.finish
            {
                last.usage = Some(usage);
            }
            return Ok(None);
        }
        // Only a finish chunk needs to wait for the separate usage report.
        let finished = chunk
            .choices
            .iter()
            .any(|choice| choice.finish_reason.is_some());
        if include_usage && (finished || self.finish.is_some()) {
            return Ok(self.finish.replace(chunk));
        }
        Ok(Some(chunk))
    }

    fn encode(chunk: StreamChunk, facts: &CallFacts<'_>) -> Result<String, CallFailure> {
        shaped_chunk(chunk, "")
            .and_then(|shaped| serde_json::to_string(&shaped))
            .map_err(|source| internal_failure(&source, facts))
    }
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

use super::convert::{
    ConvertError, TextArguments, TextCallWire, chat_messages, completion_request,
};
use super::error::{
    CallFacts, CallFailure, Raised, RawSource, convert_failure, provider_failure, raised,
};
use super::session::{DeploymentFacts, TextSession, declared, secret_text};
use crate::completion::setup::global_credentials;
use async_trait::async_trait;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_execution::{CompletionCallAnswer, CompletionSend};
use betterlite_openai::text_completion_request::{
    CompletionPrompt, CompletionRequest, PromptRefusal,
};
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::call::TextCompletionRequest as TransportRequest;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_openai::text_completion_transport::{error::TextCompletionFailure, sdk::SdkError};
use betterlite_redact::secret::Redactor;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use futures_util::StreamExt as _;
use secrecy::SecretString;
use serde::Serialize;
use std::fmt::Display;

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum TextAnswer {
    Text { response: Box<CompletionResponse> },
    Chunks { chunks: Vec<String> },
    Chat { messages: Vec<Json> },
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

#[async_trait]
pub(crate) trait StreamSender: Sync {
    async fn send(
        &self,
        session: &TextSession,
        call: CompletionSend<'_>,
    ) -> Result<CompletionStream, TextCompletionFailure>;
}

pub(crate) async fn call(
    session: &TextSession,
    wire: TextCallWire,
) -> Result<TextAnswer, CallFailure> {
    let TextCallWire {
        arguments,
        settings,
    } = wire;
    let globals = global_credentials(&settings);
    let default_key = secret_text(settings.api_key.as_ref())
        .or_else(|| secret_text(settings.openai_key.as_ref()));
    execute(session, arguments, &globals, default_key, None).await
}

pub(crate) async fn execute(
    session: &TextSession,
    arguments: TextArguments,
    globals: &GlobalCredentials,
    default_key: Option<SecretString>,
    streams: Option<&dyn StreamSender>,
) -> Result<TextAnswer, CallFailure> {
    let api_key = secret_text(arguments.api_key.as_ref()).or(default_key);
    let requested = arguments.model.clone().unwrap_or_default();
    let resolved = session.resolve(&requested, &arguments, api_key.as_ref(), globals)?;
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
    let deployment = session.resolved(
        &declared(&declared_facts),
        declared_facts.model,
        declared_facts.provider,
        declared_facts.globals,
    )?;
    answer_for(session, &deployment, &arguments, &facts, streams).await
}

// main.py's completion entry answers a mock itself, and sends everything else to the endpoint the deployment names
async fn answer_for(
    session: &TextSession,
    deployment: &ChatDeployment,
    arguments: &TextArguments,
    facts: &CallFacts<'_>,
    streams: Option<&dyn StreamSender>,
) -> Result<TextAnswer, CallFailure> {
    // a mock entry answers before any provider runs, and the SDK completion entry on the chat path applies it
    let answered = ["mock_response", "mock_tool_calls", "mock_timeout"]
        .iter()
        .filter_map(|name| arguments.extra.get(*name))
        .any(|value| !matches!(value, Json::Null));
    if answered || session.executor.endpoint(deployment) == CompletionEndpoint::Chat {
        return chat_messages(arguments, answered, facts.provider)
            .map(|messages| TextAnswer::Chat { messages })
            .map_err(|error| convert_failure(&error, facts));
    }
    sent_text(session, deployment, arguments, facts, streams).await
}

async fn sent_text(
    session: &TextSession,
    deployment: &ChatDeployment,
    arguments: &TextArguments,
    facts: &CallFacts<'_>,
    streams: Option<&dyn StreamSender>,
) -> Result<TextAnswer, CallFailure> {
    let executor = &session.executor;
    let redactor = &session.redactor;
    let failed = |error| provider_failure(&RawSource::Completion(&error), facts, redactor);
    let request = completion_request(arguments).map_err(|error| convert_failure(&error, facts))?;
    let streamed = arguments.stream == Some(true);
    let mut transport = executor
        .text_transport(deployment, &request, streamed, &session.agent_hosts)
        .await
        .map_err(failed)?;
    forward_parameters(arguments, &request, &mut transport);
    let mut logger = TracingCompletionLog;
    let call = CompletionSend {
        deployment,
        request: transport,
        streamed,
        redactor,
        logger: &mut logger,
    };
    if let (true, Some(sender)) = (streamed, streams) {
        let sent = sender.send(session, call).await;
        let stream = sent.map_err(|error| stream_failure(error, facts, redactor))?;
        return collect_stream(stream, facts, redactor).await;
    }
    match executor.send(call).await.map_err(failed)? {
        CompletionCallAnswer::Buffered(buffered) => Ok(TextAnswer::Text {
            response: buffered.response,
        }),
        CompletionCallAnswer::Streamed(chunked) => {
            collect_stream(chunked.stream, facts, redactor).await
        }
    }
}

// HttpCompletionSdk retains only TransportError's display text before headers arrive.
fn opening_status(message: &str) -> Option<u16> {
    match message {
        "the request ran past its read timeout or total deadline"
        | "the connection was not made within the connect timeout" => Some(408),
        "the connection could not be made" | "the request failed" => None,
        _ => Some(500),
    }
}

fn stream_failure(
    error: TextCompletionFailure,
    facts: &CallFacts<'_>,
    redactor: &Redactor,
) -> CallFailure {
    let (status_code, error_str, body) = match error {
        TextCompletionFailure::Wrapped(wrapped) => {
            return provider_failure(&RawSource::Stream(&wrapped), facts, redactor);
        }
        TextCompletionFailure::Raw(SdkError::Status(details)) => (
            details.status,
            details.message,
            Some(RawExceptionBody {
                kind: details.error_type,
                param: details.param,
                code: details.code,
                message: None,
                error: None,
            }),
        ),
        TextCompletionFailure::Raw(source) => {
            let message = source.to_string();
            (opening_status(&message), message, None)
        }
    };
    let input = DispatchInput::Raw(Box::new(RawException {
        model: facts.model.to_owned(),
        custom_llm_provider: facts.provider.to_owned(),
        error_str,
        status_code,
        status_code_is_synthesized: false,
        message: None,
        body,
        exception_type: String::new(),
    }));
    CallFailure(Box::new(dispatch(&input, redactor)))
}

fn forward_parameters(
    arguments: &TextArguments,
    request: &CompletionRequest,
    transport: &mut TransportRequest,
) {
    let params = &mut transport.optional_params;
    params.extend(arguments.provider_options.clone());
    for name in ["best_of", "echo", "suffix"] {
        if let Some(value) = request.passthrough.get(name) {
            params.insert(name.to_owned(), value.clone());
        }
    }
}

// The provider's stream, read to its end: a trailing usage-only chunk moves its usage onto the last chunk LiteLLM can convert.
async fn collect_stream(
    mut stream: CompletionStream,
    facts: &CallFacts<'_>,
    redactor: &Redactor,
) -> Result<TextAnswer, CallFailure> {
    let mut kept: Vec<StreamChunk> = Vec::new();
    let mut budget = StreamBudget::default();
    while let Some(item) = stream.next().await {
        let chunk =
            item.map_err(|error| provider_failure(&RawSource::Stream(&error), facts, redactor))?;
        let bytes =
            serde_json::to_vec(&chunk).map_err(|source| internal_failure(&source, facts))?;
        budget
            .charge(bytes.len())
            .map_err(|limit| internal_failure(&limit, facts))?;
        if !chunk.choices.is_empty() {
            kept.push(chunk);
            continue;
        }
        let Some(usage) = chunk.usage else {
            continue;
        };
        if let Some(last) = kept.last_mut() {
            last.usage = Some(usage);
        }
    }
    let mut chunks = Vec::with_capacity(kept.len());
    for chunk in kept {
        let shaped = shaped_chunk(chunk, "").map_err(|source| internal_failure(&source, facts))?;
        let text =
            serde_json::to_string(&shaped).map_err(|source| internal_failure(&source, facts))?;
        chunks.push(text);
    }
    Ok(TextAnswer::Chunks { chunks })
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

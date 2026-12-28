use super::convert::{
    ConvertError, TextArguments, TextCallWire, chat_messages, completion_request,
};
use super::error::{
    CallFacts, CallFailure, Raised, RawSource, convert_failure, provider_failure, raised,
};
use super::session::{DeploymentFacts, TextSession, declared, secret_text};
use crate::completion::setup::global_credentials;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::fireworks_ai_text_completion::extra_body::map_extra_body_params;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_execution::{CompletionCallAnswer, CompletionSend};
use betterlite_openai::text_completion_request::{
    CompletionPrompt, CompletionRequest, PromptRefusal,
};
use betterlite_openai::text_completion_response::CompletionResponse;
use betterlite_openai::text_completion_stream::shaped_chunk;
use betterlite_openai::text_completion_transport::call::TextCompletionRequest as TransportRequest;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use futures_util::StreamExt as _;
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

pub(crate) async fn call(
    session: &TextSession,
    wire: TextCallWire,
) -> Result<TextAnswer, CallFailure> {
    let TextCallWire {
        arguments,
        settings,
    } = wire;
    let globals = global_credentials(&settings);
    let api_key = secret_text(arguments.api_key.as_ref())
        .or_else(|| secret_text(settings.api_key.as_ref()))
        .or_else(|| secret_text(settings.openai_key.as_ref()));
    let requested = arguments.model.clone().unwrap_or_default();
    let resolved = session.resolve(&requested, &arguments, api_key.as_ref(), &globals)?;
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
        globals: &globals,
    };
    let target = declared(&declared_facts);
    let deployment = session.resolved(&target, &model, &provider, declared_facts.globals)?;
    answer_for(session, &deployment, &arguments, &facts).await
}

// main.py's completion entry answers a mock itself, and sends everything else to the endpoint the deployment names
async fn answer_for(
    session: &TextSession,
    deployment: &ChatDeployment,
    arguments: &TextArguments,
    facts: &CallFacts<'_>,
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
    sent_text(session, deployment, arguments, facts).await
}

async fn sent_text(
    session: &TextSession,
    deployment: &ChatDeployment,
    arguments: &TextArguments,
    facts: &CallFacts<'_>,
) -> Result<TextAnswer, CallFailure> {
    let executor = &session.executor;
    let redactor = &session.redactor;
    let request = completion_request(arguments).map_err(|error| convert_failure(&error, facts))?;
    let streamed = arguments.stream == Some(true);
    let mut transport = executor
        .text_transport(deployment, &request, streamed, &session.agent_hosts)
        .await
        .map_err(|failure| provider_failure(&RawSource::Completion(&failure), facts, redactor))?;
    forward_parameters(session, &request, &mut transport, facts).await?;
    let mut logger = TracingCompletionLog;
    let answer = executor
        .send(CompletionSend {
            deployment,
            request: transport,
            streamed,
            redactor,
            logger: &mut logger,
        })
        .await
        .map_err(|failure| provider_failure(&RawSource::Completion(&failure), facts, redactor))?;
    match answer {
        CompletionCallAnswer::Buffered(buffered) => Ok(TextAnswer::Text {
            response: buffered.response,
        }),
        CompletionCallAnswer::Streamed(chunked) => Ok(TextAnswer::Chunks {
            chunks: collect_stream(chunked.stream, facts, redactor).await?,
        }),
    }
}

async fn forward_parameters(
    session: &TextSession,
    request: &CompletionRequest,
    transport: &mut TransportRequest,
    facts: &CallFacts<'_>,
) -> Result<(), CallFailure> {
    if let Some(body) = request.passthrough.get("extra_body") {
        if facts.provider == "fireworks_ai" {
            let mut options = request
                .optional_params()
                .map_err(|source| internal_failure(&source, facts))?;
            if let Some(stream) = transport.optional_params.get("stream") {
                options.insert("stream".to_owned(), stream.clone());
            }
            options.insert("extra_body".to_owned(), body.clone());
            // Replace the initial options with the translation of the full caller body.
            let snapshot = session.model_cost.load();
            let mut capabilities = snapshot.catalog.as_ref();
            transport.optional_params = map_extra_body_params(
                &mut capabilities,
                transport.model.as_deref().unwrap_or_default(),
                &options,
            )
            .await;
        } else {
            transport
                .optional_params
                .insert("extra_body".to_owned(), body.clone());
        }
    }
    for name in ["best_of", "echo", "suffix"] {
        if let Some(value) = request.passthrough.get(name) {
            transport
                .optional_params
                .insert(name.to_owned(), value.clone());
        }
    }
    Ok(())
}

// The provider's stream, read to its end: a trailing usage-only chunk moves its usage onto the last chunk LiteLLM can convert.
async fn collect_stream(
    mut stream: CompletionStream,
    facts: &CallFacts<'_>,
    redactor: &Redactor,
) -> Result<Vec<String>, CallFailure> {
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
    Ok(chunks)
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

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::{
    EmbeddingInput as OpenAiEmbeddingInput, EmbeddingResponse, EmbeddingUsage, EncodingFormat,
};
use betterlite_openai::huggingface_rerank::TextTokenCounter as _;
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;
use betterlite_vertex::endpoint_target::target::TargetProvider;
use betterlite_vertex::gemini_embedding_call::call::{EmbeddingCall, Execution};
use betterlite_vertex::gemini_embedding_call::error::GeminiEmbeddingCallError;
use betterlite_vertex::gemini_embedding_call::execute::{
    Clients, Dependencies, gemini_embedding_call,
};
use betterlite_vertex::gemini_embedding_call::transport::EmbeddingTransport;
use betterlite_vertex::gemini_embedding_records::input::{EmbeddingInput, InputEntry};
use betterlite_vertex::gemini_embedding_records::response::EmbeddingReply;
use betterlite_vertex::gemini_embedding_records::usage::TextTokenCounter;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};
use http::HeaderMap;
use secrecy::SecretString;

use crate::model_hub_dispatch::tokens::Cl100k;
use crate::operation::{EmbeddingOperation, OperationError, OperationResult};
use crate::prepared::Upstream;
use crate::prepared::deployment::Deployment;

// B1341's batchEmbedContents call, its input and settings, and the typed reply execute leaves for decode
#[derive(Debug, Clone)]
pub(super) struct PreparedEmbedding {
    pub(super) model: String,
    pub(super) input: EmbeddingInput,
    pub(super) optional_params: Extra,
    pub(super) api_key: Option<SecretString>,
    pub(super) api_base: Option<String>,
    pub(super) timeout: Option<Duration>,
    pub(super) extra_headers: BTreeMap<String, String>,
    pub(super) reply: Arc<Mutex<Option<EmbeddingReply>>>,
}

// The whole main.py gemini embedding branch: no Vertex project, location or credentials reach B1341.
pub(super) fn prepare(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedEmbedding, OperationError> {
    let input = embedding_input(&operation.request.input, &operation.model)?;
    unsupported_params(operation, deployment)?;
    let mut optional_params = Extra::new();
    if let Some(dimensions) = operation.request.dimensions {
        optional_params.insert(
            String::from("outputDimensionality"),
            Json::Number(serde_json::Number::from(dimensions)),
        );
    }
    // LiteLLM maps the input_type kwarg to task_type before the batch transform reads it
    if let Some(task) = operation
        .request
        .passthrough
        .get("input_type")
        .and_then(|value| value.as_str())
    {
        optional_params.insert(String::from("task_type"), Json::Text(task.to_owned()));
    }
    Ok(PreparedEmbedding {
        model: operation.model.clone(),
        input,
        optional_params,
        api_key: deployment.api_key.clone(),
        api_base: (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone()),
        // LiteLLM's gemini branch passes no timeout, so the async handler's 600 read and 5 connect apply
        timeout: None,
        extra_headers: BTreeMap::new(),
        reply: Arc::new(Mutex::new(None)),
    })
}

// LiteLLM accepts only dimensions, pops encoding_format "float" as a no-op, and rejects the rest
// unless litellm.drop_params is on, which drops them instead.
fn unsupported_params(
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    let mut names = Vec::new();
    if operation.request.user.is_some() {
        names.push(String::from("user"));
    }
    if operation.request.encoding_format == Some(EncodingFormat::Base64) {
        names.push(String::from("encoding_format"));
    }
    if names.is_empty() || deployment.global_drop_params {
        return Ok(());
    }
    Err(OperationError::Parameters {
        source: ParameterError::Unsupported {
            model: operation.model.clone(),
            names,
        },
    })
}

fn embedding_input(
    input: &OpenAiEmbeddingInput,
    model: &str,
) -> Result<EmbeddingInput, OperationError> {
    match input {
        OpenAiEmbeddingInput::Text(text) => Ok(EmbeddingInput::Text(text.clone())),
        OpenAiEmbeddingInput::Texts(texts) => Ok(EmbeddingInput::Entries(
            texts.iter().cloned().map(InputEntry::Text).collect(),
        )),
        OpenAiEmbeddingInput::Tokens(_) | OpenAiEmbeddingInput::TokenLists(_) => {
            Err(OperationError::Parameters {
                source: ParameterError::Unsupported {
                    model: model.to_owned(),
                    names: vec![String::from("input")],
                },
            })
        }
    }
}

pub(super) async fn execute(
    prepared: &PreparedEmbedding,
    client: &ProxiedClient,
) -> Result<Upstream, OperationError> {
    run_with(prepared, client).await?;
    Ok(Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    }))
}

// LiteLLM's async batch call builds its own handler, so plan_call answers Created and reads the pooled transport.
pub(super) async fn run_with<Transport>(
    prepared: &PreparedEmbedding,
    transport: &Transport,
) -> Result<(), OperationError>
where
    Transport: EmbeddingTransport,
{
    let catalog = ModelCatalog::default();
    let mint = NoMint;
    let engine = Cl100k::new().map_err(|source| OperationError::Decode {
        operation: "gemini embedding",
        source: serde_json::Error::io(io::Error::other(source.to_string())),
    })?;
    let counter = StudioCounter(engine);
    let call = EmbeddingCall {
        provider: TargetProvider::Gemini,
        execution: Execution::Async,
        model: &prepared.model,
        input: &prepared.input,
        optional_params: &prepared.optional_params,
        api_key: prepared.api_key.as_ref(),
        api_base: prepared.api_base.as_deref(),
        credentials: None,
        vertex_project: None,
        vertex_location: None,
        timeout: prepared.timeout,
        extra_headers: &prepared.extra_headers,
    };
    let dependencies = Dependencies {
        catalog: &catalog,
        mint: &mint,
        counter: &counter,
        clients: Clients {
            supplied: None,
            pooled: transport,
        },
    };
    let reply = gemini_embedding_call(&call, &dependencies)
        .await
        .map_err(failure)?;
    let mut slot = prepared
        .reply
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *slot = Some(reply);
    Ok(())
}

pub(super) fn decode(
    prepared: &PreparedEmbedding,
    _upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let reply = prepared
        .reply
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(reply) = reply else {
        return Err(OperationError::Decode {
            operation: "gemini embedding",
            source: serde_json::Error::io(io::Error::other(
                "the gemini embedding call left no reply",
            )),
        });
    };
    Ok(OperationResult::Embedding(Box::new(embedding_response(
        reply,
    ))))
}

// LiteLLM's EmbeddingResponse, whose batch usage counts the formatted input with the model's tokenizer
fn embedding_response(reply: EmbeddingReply) -> EmbeddingResponse {
    let usage = reply.usage;
    EmbeddingResponse {
        object: String::from("list"),
        data: reply.data,
        model: reply.model,
        usage: EmbeddingUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            completion_tokens_details: None,
            prompt_tokens_details: None,
            total_tokens: usage.total_tokens,
        },
    }
}

fn failure(error: GeminiEmbeddingCallError) -> OperationError {
    match error {
        GeminiEmbeddingCallError::MissingApiKey
        | GeminiEmbeddingCallError::Target(EndpointTargetError::GeminiApiKey) => {
            OperationError::MissingApiKey
        }
        GeminiEmbeddingCallError::PostStatus { status, body } => OperationError::Provider {
            response: Box::new(UpstreamResponse {
                status,
                headers: HeaderMap::new(),
                body: body.into_bytes(),
            }),
        },
        GeminiEmbeddingCallError::FileStatus { file, status, body } => OperationError::Provider {
            response: Box::new(UpstreamResponse {
                status,
                headers: HeaderMap::new(),
                body: format!("Error fetching file {file}: {status} {body}").into_bytes(),
            }),
        },
        GeminiEmbeddingCallError::Transport { source, .. } => OperationError::Http { source },
        GeminiEmbeddingCallError::BodyTooLarge { limit } => OperationError::TooLarge { limit },
        GeminiEmbeddingCallError::Decode(source) => OperationError::Decode {
            operation: "gemini embedding",
            source,
        },
        GeminiEmbeddingCallError::Encode(source) => OperationError::Encode { source },
        other @ (GeminiEmbeddingCallError::Mint(_)
        | GeminiEmbeddingCallError::Target(_)
        | GeminiEmbeddingCallError::Header { .. }
        | GeminiEmbeddingCallError::Url { .. }
        | GeminiEmbeddingCallError::MetadataShape { .. }
        | GeminiEmbeddingCallError::MetadataField { .. }
        | GeminiEmbeddingCallError::Records(_)) => OperationError::Decode {
            operation: "gemini embedding",
            source: serde_json::Error::io(io::Error::other(other.to_string())),
        },
    }
}

// LiteLLM's Studio branch never mints a Vertex token; a call that asked for one would answer this error.
struct NoMint;

impl MintAccessToken for NoMint {
    fn mint<'mint>(
        &'mint self,
        _credentials: Option<&'mint ConfiguredCredentials>,
        _project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }
}

// LiteLLM counts an unknown model's text with cl100k_base, as betterlite's bundled engine does
struct StudioCounter(Cl100k);

impl TextTokenCounter for StudioCounter {
    fn count_text(&self, model: &str, text: &str) -> Result<u32, CountError> {
        let count = self.0.count(model, text)?;
        u32::try_from(count).map_err(|_error| CountError::Overflow)
    }
}

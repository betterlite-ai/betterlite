use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::vertex_errors::map_vertex_exception;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Extra;
use betterlite_openai::embedding::{EmbeddingResponse, EmbeddingUsage};
use betterlite_openai::huggingface_rerank::TextTokenCounter as _;
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;
use betterlite_vertex::endpoint_target::target::TargetProvider;
use betterlite_vertex::gemini_embedding_call::call::{DEFAULT_TIMEOUT, EmbeddingCall, Execution};
use betterlite_vertex::gemini_embedding_call::error::GeminiEmbeddingCallError;
use betterlite_vertex::gemini_embedding_call::execute::{
    Clients, Dependencies, gemini_embedding_call,
};
use betterlite_vertex::gemini_embedding_call::transport::EmbeddingTransport;
use betterlite_vertex::gemini_embedding_records::input::EmbeddingInput;
use betterlite_vertex::gemini_embedding_records::response::EmbeddingReply;
use betterlite_vertex::gemini_embedding_records::usage::TextTokenCounter;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};
use http::HeaderMap;
use secrecy::SecretString;

use self::params::{embedding_input, headers, optional_params, unsupported_params};
use crate::model_hub_dispatch::tokens::Cl100k;
use crate::operation::{EmbeddingOperation, OperationError, OperationResult};
use crate::prepared::Upstream;
use crate::prepared::body::{parameter_policy, request_fields};
use crate::prepared::deployment::Deployment;

mod params;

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
    let fields = request_fields(&operation.request, "embedding")?;
    let (policy, _call_drop) = parameter_policy(&fields, deployment)?;
    unsupported_params(operation, &policy)?;
    Ok(PreparedEmbedding {
        model: operation.model.clone(),
        input,
        optional_params: optional_params(&fields, operation.request.dimensions, &policy)?,
        api_key: deployment.api_key.clone(),
        api_base: (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone()),
        // LiteLLM's gemini branch leaves batch_embeddings' own 300 second timeout in place
        timeout: Some(DEFAULT_TIMEOUT),
        extra_headers: headers(&fields)?,
        reply: Arc::new(Mutex::new(None)),
    })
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
            response: Box::new(vertex_response(status, format!("Error: {status} {body}"))),
        },
        GeminiEmbeddingCallError::FileStatus { file, status, body } => OperationError::Provider {
            response: Box::new(vertex_response(
                status,
                format!("Error fetching file {file}: {status} {body}"),
            )),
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

// The async transport raises a status-bearing error whose message is the body, so the vertex mapper reads both
fn vertex_response(status: u16, text: String) -> UpstreamResponse {
    let facts = ProviderErrorFacts {
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: None,
        body: None,
        headers: None,
        response: None,
        litellm_response_headers: None,
        request: None,
    };
    let status = map_vertex_exception(&facts, &text, "gemini", None)
        .map_or(500, |class| class.metadata().status_code);
    UpstreamResponse {
        status,
        headers: HeaderMap::new(),
        body: text.into_bytes(),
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

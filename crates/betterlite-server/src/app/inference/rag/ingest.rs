use std::sync::Arc;

use betterlite_config::tls::TlsPolicy;
use betterlite_rag::bedrock_ingestion::client::clock::SystemClock;
use betterlite_rag::bedrock_ingestion::client::credentials::ChainResolver;
use betterlite_rag::bedrock_provisioning::transport::HttpRagTransport;
use betterlite_rag::rag_ingest_entry::registry::deps::{RagIngestDeps, UuidIds};
use betterlite_rag::rag_step_ports::ocr::client::ocr_port;
use betterlite_rag::rag_step_ports::url_fetch::ssrf_checked;
use betterlite_rag::rag_store_ports::gemini::GeminiHttp;
use betterlite_rag::rag_store_ports::openai::{OpenAiFilePort, OpenAiStorePort, OpenAiUploadPort};
use betterlite_rag::rag_store_ports::vertex_http::VertexRagHttp;
use betterlite_rag::rag_store_ports::vertex_token::VertexTokenSource;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_ops::rag_credential_lookup::CredentialLookup;

use super::MountError;
use super::embedder::RouterEmbedding;
use crate::api::rerank_routes::direct::environment;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

// every ingest port over the proxy's one pooled client, as get_async_httpx_client(RAG) hands out its pooled client
pub(super) fn ingest_deps(state: &Arc<ServerState>) -> Result<RagIngestDeps, MountError> {
    let shared = &state.shared;
    let http = shared.http.clone();
    let client = Arc::new(http.clone());
    let environment = environment(state);
    let tls = TlsPolicy::resolve(&state.config, &shared.environment, None)?;
    let aws = &shared.aws_credentials;
    let ocr = ocr_port(http.clone(), &tls.verification, &environment, aws);
    let uploader = ssrf_checked(http, &state.config.sections.user_url_policy);
    let registry = Arc::clone(&shared.credentials);
    let cache = Arc::new(vertex_credential_cache(state));
    let store = Arc::clone(&client);
    let files = Arc::clone(&client);
    let uploads = Arc::clone(&client);
    let gemini = Arc::clone(&client);
    let rag_http = Arc::clone(&client);
    Ok(RagIngestDeps {
        ocr,
        uploader: Arc::new(uploader),
        credentials: Arc::new(CredentialLookup { registry }),
        embedder: Arc::new(RouterEmbedding(Arc::clone(state))),
        openai_store: Arc::new(OpenAiStorePort { client: store }),
        openai_vector_file: Arc::new(OpenAiFilePort { client: files }),
        openai_file_upload: Arc::new(OpenAiUploadPort { client: uploads }),
        gemini: Arc::new(GeminiHttp { client: gemini }),
        vertex_token: Arc::new(VertexTokenSource { cache }),
        vertex_http: Arc::new(VertexRagHttp { client: rag_http }),
        transport: HttpRagTransport { client },
        aws_credentials: Arc::new(ChainResolver(aws.clone())),
        clock: Arc::new(SystemClock),
        ids: Arc::new(UuidIds),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?),
        environment,
        vertex_settings: state.config.sections.vertex_credential_sources.clone(),
    })
}

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_openai::chat::ChatMessage;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders;
use betterlite_server_mcp::mcp::semantic_filter::catalog::ToolCatalog;
use betterlite_server_mcp::mcp::semantic_filter::{
    FilterEncoders, SemanticFilterSettings, SemanticMCPToolFilter,
};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

// the four SemanticMCPToolFilter entry points a case can drive; a case names its own vectors so the embedding model never runs and the answer depends on cosine scores alone
#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(crate) enum Input {
    Init(Configured),
    Build(Configured),
    Filter(FilterInput),
    ExtractQuery(ExtractInput),
}

#[derive(Deserialize)]
pub(crate) struct Configured {
    embedding_model: String,
    enabled: bool,
    top_k: usize,
    similarity_threshold: f64,
    vectors: HashMap<String, Vector>,
}

#[derive(Deserialize)]
pub(crate) struct FilterInput {
    embedding_model: String,
    enabled: bool,
    top_k: usize,
    similarity_threshold: f64,
    vectors: HashMap<String, Vector>,
    query: String,
    tools: Vec<GatewayTool>,
    requested_top_k: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct ExtractInput {
    messages: Vec<ChatMessage>,
}

#[derive(Serialize)]
struct StateReport {
    enabled: bool,
    embedding_model: String,
    top_k: usize,
    similarity_threshold: f64,
    has_tool_router: bool,
    context_window_error: Option<String>,
}

#[derive(Serialize)]
struct FilterReport {
    tool_names: Vec<String>,
    has_tool_router: bool,
    context_window_error: Option<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(run_operation(input))
    }
}

async fn run_operation(input: &Input) -> HelperResult {
    match input {
        Input::Init(configured) => Ok(serde_json::to_value(init(configured).await)?),
        Input::Build(configured) => {
            let report = build(configured).await?;
            Ok(serde_json::to_value(report)?)
        }
        Input::Filter(case) => {
            let report = run_filter(case).await?;
            Ok(serde_json::to_value(report)?)
        }
        Input::ExtractQuery(case) => {
            let filter = filter_with("unused-embedding", true, 10_usize, 0.3_f64, &HashMap::new());
            Ok(serde_json::to_value(
                filter.extract_user_query(&case.messages),
            )?)
        }
    }
}

async fn init(configured: &Configured) -> StateReport {
    let filter = filter_with(
        &configured.embedding_model,
        configured.enabled,
        configured.top_k,
        configured.similarity_threshold,
        &configured.vectors,
    );
    state_report(&filter, configured).await
}

async fn build(configured: &Configured) -> Result<StateReport, Box<HelperError>> {
    let filter = filter_with(
        &configured.embedding_model,
        configured.enabled,
        configured.top_k,
        configured.similarity_threshold,
        &configured.vectors,
    );
    filter
        .build_router_from_mcp_registry(&EmptyCatalog)
        .await
        .or_value_error()?;
    Ok(state_report(&filter, configured).await)
}

async fn run_filter(case: &FilterInput) -> Result<FilterReport, Box<HelperError>> {
    let filter = filter_with(
        &case.embedding_model,
        case.enabled,
        case.top_k,
        case.similarity_threshold,
        &case.vectors,
    );
    let filtered = filter
        .filter_tools(&case.query, &case.tools, case.requested_top_k)
        .await
        .or_value_error()?;
    let status = filter.status().await;
    Ok(FilterReport {
        tool_names: filtered.into_iter().map(|tool| tool.name).collect(),
        has_tool_router: status.router_built,
        context_window_error: status.context_window_error,
    })
}

fn filter_with(
    embedding_model: &str,
    enabled: bool,
    top_k: usize,
    similarity_threshold: f64,
    vectors: &HashMap<String, Vector>,
) -> SemanticMCPToolFilter {
    let mut settings = SemanticFilterSettings::new(embedding_model.to_owned());
    settings.enabled = enabled;
    settings.top_k = top_k;
    settings.similarity_threshold = similarity_threshold;
    // LiteLLM's replay router answers Router.embedding and Router.aembedding from the same vectors
    let replay = Arc::new(ReplayEmbedders {
        embedder: ReplayEmbedder {
            vectors: Arc::new(vectors.clone()),
        },
    });
    let encoders = FilterEncoders {
        embedding: Arc::<ReplayEmbedders>::clone(&replay),
        aembedding: replay,
    };
    SemanticMCPToolFilter::new(settings, encoders)
}

async fn state_report(filter: &SemanticMCPToolFilter, configured: &Configured) -> StateReport {
    let status = filter.status().await;
    StateReport {
        enabled: configured.enabled,
        embedding_model: configured.embedding_model.clone(),
        top_k: configured.top_k,
        similarity_threshold: configured.similarity_threshold,
        has_tool_router: status.router_built,
        context_window_error: status.context_window_error,
    }
}

struct EmptyCatalog;

#[async_trait]
impl ToolCatalog for EmptyCatalog {
    async fn server_ids(&self) -> Vec<String> {
        Vec::new()
    }

    async fn tools_for_server(&self, _server_id: &str) -> Vec<GatewayTool> {
        Vec::new()
    }
}

#[derive(Clone)]
struct ReplayEmbedder {
    vectors: Arc<HashMap<String, Vector>>,
}

#[async_trait]
impl Embedder for ReplayEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        let mut embedded = Vec::with_capacity(texts.len());
        for text in texts {
            let vector = self
                .vectors
                .get(text)
                .cloned()
                .ok_or_else(|| EmbedError::Other(format!("no replay vector for {text}")))?;
            embedded.push(vector);
        }
        Ok(embedded)
    }
}

struct ReplayEmbedders {
    embedder: ReplayEmbedder,
}

impl RouterEmbedders for ReplayEmbedders {
    fn embedder(&self, _embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(self.embedder.clone())
    }
}

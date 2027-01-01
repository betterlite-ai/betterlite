use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders;
use betterlite_server_mcp::mcp::semantic_filter::{
    FilterEncoders, SemanticFilterSettings, SemanticMCPToolFilter,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::index::FilterIndex;
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};
use serde_json::{Value, json};

use super::ToolSpec;

// the fixed query that seeds the index the way a startup registry build leaves it; a case needs a replay vector for it
const SEED_QUERY: &str = "seed";

pub(crate) struct ScriptedRuntime {
    vectors: HashMap<String, Vector>,
    seed_tools: Vec<ToolSpec>,
    expanded: Vec<Value>,
}

impl ScriptedRuntime {
    pub(crate) const fn new(
        vectors: HashMap<String, Vector>,
        seed_tools: Vec<ToolSpec>,
        expanded: Vec<Value>,
    ) -> Self {
        Self {
            vectors,
            seed_tools,
            expanded,
        }
    }
}

#[async_trait]
impl SemanticFilterRuntime for ScriptedRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        let index = FilterIndex {
            filter: filter_with(settings, &self.vectors),
        };
        if settings.enabled && !self.seed_tools.is_empty() {
            let seed_tools: Vec<Value> = self
                .seed_tools
                .iter()
                .map(|spec| json!({"name": spec.name, "description": spec.description}))
                .collect();
            let _seeded = index.filter_tool_names(SEED_QUERY, &seed_tools).await?;
        }
        let built: Arc<dyn SemanticToolIndex> = Arc::new(index);
        Ok(built)
    }

    async fn expand_mcp_tools(
        &self,
        _tools: &[Value],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<Value>, SemanticFilterError> {
        Ok(self.expanded.clone())
    }

    async fn served_mcp_names(&self, _names: BTreeSet<String>) -> BTreeSet<String> {
        BTreeSet::new()
    }
}

fn filter_with(
    settings: &SemanticToolFilterSettings,
    vectors: &HashMap<String, Vector>,
) -> SemanticMCPToolFilter {
    let mut resolved = SemanticFilterSettings::new(settings.embedding_model.clone());
    resolved.enabled = settings.enabled;
    resolved.top_k = settings.top_k;
    resolved.similarity_threshold = settings.similarity_threshold;
    let replay = Arc::new(ReplayEmbedders {
        embedder: ReplayEmbedder {
            vectors: Arc::new(vectors.clone()),
        },
    });
    let encoders = FilterEncoders {
        embedding: Arc::<ReplayEmbedders>::clone(&replay),
        aembedding: replay,
    };
    SemanticMCPToolFilter::new(resolved, encoders)
}

#[derive(Clone)]
struct ReplayEmbedder {
    vectors: Arc<HashMap<String, Vector>>,
}

#[async_trait]
impl Embedder for ReplayEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        texts
            .iter()
            .map(|text| {
                self.vectors
                    .get(text)
                    .cloned()
                    .ok_or_else(|| EmbedError::Other(format!("no replay vector for {text}")))
            })
            .collect()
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

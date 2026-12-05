use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::chat::ChatMessage;
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server::mcp::search_handlers::ports::RouterEmbedders;
use betterlite_server::mcp::semantic_filter::tool::SemanticTool;
use betterlite_server::mcp::semantic_filter::{SemanticFilterSettings, SemanticMCPToolFilter};
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};
use serde_json::Value;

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
        let filter = filter_with(settings, &self.vectors);
        let mut indexed = BTreeSet::new();
        if settings.enabled && !self.seed_tools.is_empty() {
            let seed_tools: Vec<JsonTool> = self
                .seed_tools
                .iter()
                .map(|spec| JsonTool {
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                })
                .collect();
            filter
                .filter_tools(SEED_QUERY, &seed_tools, None)
                .await
                .map_err(|error| SemanticFilterError::ContextWindow(error.to_string()))?;
            if filter.status().await.router_built {
                indexed = seed_tools
                    .iter()
                    .map(|tool| tool.name.clone())
                    .filter(|name| !name.is_empty())
                    .collect();
            }
        }
        let index: Arc<dyn SemanticToolIndex> = Arc::new(FilterIndex { filter, indexed });
        Ok(index)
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
    SemanticMCPToolFilter::new(
        resolved,
        Arc::new(ReplayEmbedders {
            embedder: ReplayEmbedder {
                vectors: Arc::new(vectors.clone()),
            },
        }),
    )
}

struct FilterIndex {
    filter: SemanticMCPToolFilter,
    indexed: BTreeSet<String>,
}

#[async_trait]
impl SemanticToolIndex for FilterIndex {
    fn extract_user_query(&self, messages: &[Value]) -> String {
        let parsed: Vec<ChatMessage> = messages
            .iter()
            .filter_map(|message| serde_json::from_value(message.clone()).ok())
            .collect();
        self.filter.extract_user_query(&parsed)
    }

    async fn filter_tool_names(
        &self,
        query: &str,
        available: &[Value],
    ) -> Result<Vec<String>, SemanticFilterError> {
        let tools: Vec<JsonTool> = available.iter().map(JsonTool::from_value).collect();
        let filtered = self
            .filter
            .filter_tools(query, &tools, None)
            .await
            .map_err(|error| SemanticFilterError::ContextWindow(error.to_string()))?;
        Ok(filtered.into_iter().map(|tool| tool.name).collect())
    }

    async fn indexes_tool(&self, name: &str) -> bool {
        self.indexed.contains(name)
    }

    async fn is_ready(&self) -> bool {
        self.filter.status().await.router_built
    }
}

// the (name, description) pair _extract_tool_info reads from an OpenAI function dict, with the name as the description when none is sent
#[derive(Clone)]
struct JsonTool {
    name: String,
    description: String,
}

impl JsonTool {
    fn from_value(value: &Value) -> Self {
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| name.clone());
        Self { name, description }
    }
}

impl SemanticTool for JsonTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        self.description.clone()
    }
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

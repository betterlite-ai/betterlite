use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use async_trait::async_trait;
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_semantic::{EmbedError, Embedder, Vector};
use tokio::sync::Barrier;

use crate::mcp::search_handlers::ports::RouterEmbedders;
use crate::mcp::semantic_filter::SemanticFilterSettings;
use crate::mcp::semantic_filter::SemanticMCPToolFilter;
use crate::mcp::semantic_filter::catalog::ToolCatalog;
use crate::mcp::semantic_filter::tool::SemanticTool;

#[derive(Clone, Debug)]
pub(crate) enum ReplayFailure {
    Http { status_code: u16, detail: String },
    Other(String),
}

#[derive(Clone)]
pub(crate) struct FixedEmbedder {
    vectors: Arc<HashMap<String, Vector>>,
    failure: Option<(String, ReplayFailure)>,
    drop_vectors: usize,
    pub(crate) batches: Arc<Mutex<Vec<Vec<String>>>>,
}

impl FixedEmbedder {
    pub(crate) fn new(vectors: &[(&str, &[f64])]) -> Self {
        let vectors = vectors
            .iter()
            .map(|(text, vector)| ((*text).to_owned(), vector.to_vec()))
            .collect();
        Self {
            vectors: Arc::new(vectors),
            failure: None,
            drop_vectors: 0,
            batches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn dropping(vectors: &[(&str, &[f64])], drop_vectors: usize) -> Self {
        let mut embedder = Self::new(vectors);
        embedder.drop_vectors = drop_vectors;
        embedder
    }

    pub(crate) fn failing(
        vectors: &[(&str, &[f64])],
        trigger: &str,
        failure: ReplayFailure,
    ) -> Self {
        let mut embedder = Self::new(vectors);
        embedder.failure = Some((trigger.to_owned(), failure));
        embedder
    }

    pub(crate) fn batches(&self) -> Vec<Vec<String>> {
        self.batches.lock().unwrap().clone()
    }
}

#[async_trait]
impl Embedder for FixedEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        self.batches.lock().unwrap().push(texts.to_vec());
        if let Some((trigger, failure)) = &self.failure
            && texts.iter().any(|text| text == trigger)
        {
            return Err(match failure {
                ReplayFailure::Http {
                    status_code,
                    detail,
                } => EmbedError::Http {
                    status_code: *status_code,
                    detail: detail.clone(),
                },
                ReplayFailure::Other(message) => EmbedError::Other(message.clone()),
            });
        }
        let mut vectors = Vec::with_capacity(texts.len());
        for text in texts {
            let vector = self
                .vectors
                .get(text)
                .cloned()
                .ok_or_else(|| EmbedError::Other(format!("no replay vector for {text}")))?;
            vectors.push(vector);
        }
        vectors.truncate(vectors.len().saturating_sub(self.drop_vectors));
        Ok(vectors)
    }
}

pub(crate) struct FakeEmbedders {
    pub(crate) embedder: FixedEmbedder,
}

impl RouterEmbedders for FakeEmbedders {
    fn embedder(&self, _embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(self.embedder.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DemoTool {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
}

impl DemoTool {
    pub(crate) fn new(name: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: Some(description.to_owned()),
        }
    }
}

impl SemanticTool for DemoTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        self.description
            .clone()
            .unwrap_or_else(|| self.name.clone())
    }
}

pub(crate) async fn poll_pending_once<F: Future>(mut future: Pin<&mut F>) -> bool {
    poll_fn(|context| Poll::Ready(future.as_mut().poll(context).is_pending())).await
}

pub(crate) fn settings() -> SemanticFilterSettings {
    SemanticFilterSettings::new(String::from("test-embedding"))
}

pub(crate) fn filter_with(
    embedder: FixedEmbedder,
    settings: SemanticFilterSettings,
) -> SemanticMCPToolFilter {
    SemanticMCPToolFilter::new(settings, Arc::new(FakeEmbedders { embedder }))
}

pub(crate) fn gateway_tool(name: &str, description: &str) -> GatewayTool {
    GatewayTool {
        name: name.to_owned(),
        description: Some(description.to_owned()),
        input_schema: None,
        title: None,
        execution: None,
        output_schema: None,
        icons: None,
        annotations: None,
        meta: None,
    }
}

pub(crate) struct StaticCatalog {
    pub(crate) servers: Vec<(String, Vec<GatewayTool>)>,
}

impl StaticCatalog {
    pub(crate) fn new(servers: Vec<(&str, Vec<GatewayTool>)>) -> Self {
        Self {
            servers: servers
                .into_iter()
                .map(|(id, tools)| (id.to_owned(), tools))
                .collect(),
        }
    }
}

#[async_trait]
impl ToolCatalog for StaticCatalog {
    async fn server_ids(&self) -> Vec<String> {
        self.servers.iter().map(|(id, _)| id.clone()).collect()
    }

    async fn tools_for_server(&self, server_id: &str) -> Vec<GatewayTool> {
        match self.servers.iter().find(|(id, _)| id == server_id) {
            Some((_, tools)) => tools.clone(),
            None => Vec::new(),
        }
    }
}

pub(crate) struct EmptyCatalog;

#[async_trait]
impl ToolCatalog for EmptyCatalog {
    async fn server_ids(&self) -> Vec<String> {
        Vec::new()
    }

    async fn tools_for_server(&self, _server_id: &str) -> Vec<GatewayTool> {
        Vec::new()
    }
}

pub(crate) struct BarrierCatalog {
    pub(crate) ids: Vec<String>,
    pub(crate) barrier: Arc<Barrier>,
}

#[async_trait]
impl ToolCatalog for BarrierCatalog {
    async fn server_ids(&self) -> Vec<String> {
        self.ids.clone()
    }

    async fn tools_for_server(&self, server_id: &str) -> Vec<GatewayTool> {
        self.barrier.wait().await;
        vec![gateway_tool(server_id, "a tool on this server")]
    }
}

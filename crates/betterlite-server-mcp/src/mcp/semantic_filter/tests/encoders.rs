use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_semantic::{EmbedError, Embedder, Vector};

use super::support::{DemoTool, StaticCatalog, gateway_tool, settings};
use crate::mcp::search_handlers::ports::RouterEmbedders;
use crate::mcp::semantic_filter::runtime::ensure_tools_indexed;
use crate::mcp::semantic_filter::{FilterEncoders, SemanticMCPToolFilter};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Port {
    Embedding,
    Aembedding,
}

type Calls = Arc<Mutex<Vec<(Port, String, Vec<String>)>>>;

#[derive(Clone)]
struct PortEmbedder {
    port: Port,
    model: String,
    calls: Calls,
    vectors: Arc<HashMap<String, Vector>>,
    failing: Option<String>,
}

#[async_trait]
impl Embedder for PortEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        let call = (self.port, self.model.clone(), texts.to_vec());
        self.calls.lock().unwrap().push(call);
        if let Some(trigger) = &self.failing
            && texts.contains(trigger)
        {
            return Err(EmbedError::Other(String::from("provider is down")));
        }
        Ok(texts
            .iter()
            .map(|text| self.vectors.get(text).cloned().unwrap())
            .collect())
    }
}

impl RouterEmbedders for PortEmbedder {
    fn embedder(&self, embedding_model: &str) -> Box<dyn Embedder> {
        let mut embedder = self.clone();
        embedder.model = embedding_model.to_owned();
        Box::new(embedder)
    }
}

struct Recorded {
    filter: SemanticMCPToolFilter,
    calls: Calls,
}

impl Recorded {
    fn calls(&self) -> Vec<(Port, Vec<String>)> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .map(|(port, _model, texts)| (*port, texts.clone()))
            .collect()
    }

    fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
}

fn recorded(failing: Option<&str>) -> Recorded {
    let vectors: HashMap<String, Vector> = [
        ("test", vec![1.0_f64, 1.0_f64]),
        ("weather tool", vec![1.0_f64, 0.0_f64]),
        ("stock tool", vec![0.0_f64, 1.0_f64]),
        ("weather today", vec![1.0_f64, 0.1_f64]),
    ]
    .into_iter()
    .map(|(text, vector)| (text.to_owned(), vector))
    .collect();
    let calls = Calls::default();
    let port = |port| PortEmbedder {
        port,
        model: String::new(),
        calls: Arc::clone(&calls),
        vectors: Arc::new(vectors.clone()),
        failing: failing.map(str::to_owned),
    };
    let encoders = FilterEncoders {
        embedding: Arc::new(port(Port::Embedding)),
        aembedding: Arc::new(port(Port::Aembedding)),
    };
    Recorded {
        filter: SemanticMCPToolFilter::new(settings(), encoders),
        calls,
    }
}

fn texts(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn weather_catalog() -> StaticCatalog {
    StaticCatalog::new(vec![(
        "one",
        vec![
            gateway_tool("weather", "weather tool"),
            gateway_tool("stocks", "stock tool"),
        ],
    )])
}

#[tokio::test]
async fn build_probes_then_embeds_descriptions_through_embedding() {
    let run = recorded(None);
    run.filter
        .build_router_from_mcp_registry(&weather_catalog())
        .await
        .unwrap();
    assert_eq!(
        run.calls(),
        vec![
            (Port::Embedding, texts(&["test"])),
            (Port::Embedding, texts(&["weather tool", "stock tool"])),
        ]
    );
    let models: Vec<String> = run
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_port, model, _texts)| model.clone())
        .collect();
    assert_eq!(models, vec![String::from("test-embedding"); 2]);
    assert!(run.filter.status().await.router_built);
}

#[tokio::test]
async fn build_stops_when_the_probe_fails() {
    let run = recorded(Some("test"));
    let error = run
        .filter
        .build_router_from_mcp_registry(&weather_catalog())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("provider is down"));
    assert_eq!(run.calls(), vec![(Port::Embedding, texts(&["test"]))]);
    assert!(!run.filter.status().await.router_built);
}

#[tokio::test]
async fn query_embeds_through_embedding() {
    let run = recorded(None);
    run.filter
        .build_router_from_mcp_registry(&weather_catalog())
        .await
        .unwrap();
    run.clear();
    let available = vec![
        DemoTool::new("weather", "weather tool"),
        DemoTool::new("stocks", "stock tool"),
    ];
    let kept = run
        .filter
        .filter_tools("weather today", &available, Some(1))
        .await
        .unwrap();
    assert_eq!(kept, vec![DemoTool::new("weather", "weather tool")]);
    assert_eq!(
        run.calls(),
        vec![(Port::Embedding, texts(&["weather today"]))]
    );
}

#[tokio::test]
async fn request_time_index_without_a_router_probes_then_aembeds() {
    let run = recorded(None);
    let available = vec![DemoTool::new("weather", "weather tool")];
    ensure_tools_indexed(&run.filter, &available).await.unwrap();
    assert_eq!(
        run.calls(),
        vec![
            (Port::Embedding, texts(&["test"])),
            (Port::Aembedding, texts(&["weather tool"])),
        ]
    );
    assert!(run.filter.status().await.router_built);
}

#[tokio::test]
async fn request_time_index_skips_the_add_when_the_probe_fails() {
    let run = recorded(Some("test"));
    let available = vec![DemoTool::new("weather", "weather tool")];
    let error = ensure_tools_indexed(&run.filter, &available)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("provider is down"));
    assert_eq!(run.calls(), vec![(Port::Embedding, texts(&["test"]))]);
    assert!(!run.filter.indexes_tool("weather").await);
}

#[tokio::test]
async fn request_time_index_with_a_router_only_aembeds() {
    let run = recorded(None);
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", "weather tool")])]);
    run.filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    run.clear();
    let available = vec![
        DemoTool::new("weather", "weather tool"),
        DemoTool::new("stocks", "stock tool"),
    ];
    ensure_tools_indexed(&run.filter, &available).await.unwrap();
    assert_eq!(
        run.calls(),
        vec![(Port::Aembedding, texts(&["stock tool"]))]
    );
    assert!(run.filter.indexes_tool("stocks").await);
}

#[tokio::test]
async fn indexes_tool_reads_the_names_a_failed_build_saw() {
    let run = recorded(Some("stock tool"));
    let catalog = StaticCatalog::new(vec![(
        "one",
        vec![
            gateway_tool("weather", "weather tool"),
            gateway_tool("stocks", "stock tool"),
            gateway_tool("", "unnamed tool"),
        ],
    )]);
    let _failed = run.filter.build_router_from_mcp_registry(&catalog).await;
    assert!(!run.filter.status().await.router_built);
    assert!(run.filter.indexes_tool("weather").await);
    assert!(run.filter.indexes_tool("stocks").await);
    assert!(!run.filter.indexes_tool("search").await);
    assert!(!run.filter.indexes_tool("").await);
}

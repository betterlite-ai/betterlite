#![cfg(test)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_semantic::{EmbedError, Embedder, Vector};
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders;
use betterlite_server_mcp::mcp::semantic_filter::catalog::ToolCatalog;
use betterlite_server_mcp::mcp::semantic_filter::{
    FilterEncoders, SemanticFilterSettings, SemanticMCPToolFilter,
};

use super::FilterIndex;
use crate::hooks::mcp_semantic_filter::{SemanticFilterError, SemanticToolIndex as _};

const CONTEXT_ERROR: &str = "This model's maximum context length is 8192 tokens";

#[derive(Clone)]
struct Replay {
    vectors: Arc<HashMap<String, Vector>>,
    context_error_on: Option<String>,
}

#[async_trait]
impl Embedder for Replay {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        if let Some(trigger) = &self.context_error_on
            && texts.contains(trigger)
        {
            return Err(EmbedError::Http {
                status_code: 400,
                detail: CONTEXT_ERROR.to_owned(),
            });
        }
        let mut vectors = Vec::new();
        for text in texts {
            let vector = self.vectors.get(text).cloned();
            vectors.push(vector.ok_or_else(|| EmbedError::Other(format!("no vector for {text}")))?);
        }
        Ok(vectors)
    }
}

impl RouterEmbedders for Replay {
    fn embedder(&self, _embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(self.clone())
    }
}

struct OneServer {
    tools: Vec<GatewayTool>,
}

#[async_trait]
impl ToolCatalog for OneServer {
    async fn server_ids(&self) -> Vec<String> {
        vec![String::from("alpha")]
    }

    async fn tools_for_server(&self, _server_id: &str) -> Vec<GatewayTool> {
        self.tools.clone()
    }
}

fn gateway_tool(name: &str, description: &str) -> GatewayTool {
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

fn index(context_error_on: Option<&str>) -> FilterIndex {
    let vectors: HashMap<String, Vector> = [
        ("test", vec![1.0_f64, 1.0_f64]),
        ("weather tool", vec![1.0_f64, 0.0_f64]),
        ("stocks", vec![0.0_f64, 1.0_f64]),
        ("weather today", vec![1.0_f64, 0.1_f64]),
    ]
    .into_iter()
    .map(|(text, vector)| (text.to_owned(), vector))
    .collect();
    let replay = Arc::new(Replay {
        vectors: Arc::new(vectors),
        context_error_on: context_error_on.map(str::to_owned),
    });
    let mut settings = SemanticFilterSettings::new(String::from("embed"));
    settings.top_k = 1;
    let encoders = FilterEncoders {
        embedding: Arc::<Replay>::clone(&replay),
        aembedding: replay,
    };
    FilterIndex {
        filter: SemanticMCPToolFilter::new(settings, encoders),
    }
}

async fn built(index: &FilterIndex) {
    let catalog = OneServer {
        tools: vec![gateway_tool("weather", "weather tool")],
    };
    index
        .filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
}

#[test]
fn extract_user_query_skips_messages_that_do_not_decode() {
    let messages: Vec<JsonValue> = serde_json::from_str(
        r#"[{"role":"user","content":"weather today"},"not a message",{"role":"assistant","content":"sunny"}]"#,
    )
    .unwrap();
    assert_eq!(index(None).extract_user_query(&messages), "weather today");
}

#[test]
fn extract_user_query_is_empty_without_a_user_message() {
    let messages: Vec<JsonValue> = serde_json::from_str(r#"[{"content":"no role"}]"#).unwrap();
    assert_eq!(index(None).extract_user_query(&messages), "");
}

#[tokio::test]
async fn filter_tool_names_answers_the_kept_names() {
    let index = index(None);
    let available: Vec<JsonValue> = serde_json::from_str(
        r#"[{"name":"weather","description":"weather tool"},{"name":"stocks"}]"#,
    )
    .unwrap();
    let kept = index
        .filter_tool_names("weather today", &available)
        .await
        .unwrap();
    assert_eq!(kept, vec![String::from("weather")]);
}

#[tokio::test]
async fn filter_tool_names_takes_the_name_for_a_null_description() {
    let index = index(None);
    let available: Vec<JsonValue> = serde_json::from_str(
        r#"[{"name":"weather","description":"weather tool"},{"name":"stocks","description":null}]"#,
    )
    .unwrap();
    let kept = index.filter_tool_names("stocks", &available).await;
    assert_eq!(kept.unwrap(), vec![String::from("stocks")]);
}

#[tokio::test]
async fn filter_tool_names_refuses_a_tool_that_does_not_decode() {
    let available: Vec<JsonValue> = serde_json::from_str(r#"[{"name":5}]"#).unwrap();
    let error = index(None)
        .filter_tool_names("weather today", &available)
        .await
        .unwrap_err();
    let SemanticFilterError::Failed(text) = error else {
        panic!("a malformed tool is not a context window failure");
    };
    assert!(text.starts_with("an MCP tool could not be read"), "{text}");
}

#[tokio::test]
async fn filter_tool_names_answers_a_context_window_failure_with_its_text() {
    let index = index(Some("weather tool"));
    built(&index).await;
    let available: Vec<JsonValue> =
        serde_json::from_str(r#"[{"name":"weather","description":"weather tool"}]"#).unwrap();
    let error = index
        .filter_tool_names("weather today", &available)
        .await
        .unwrap_err();
    let SemanticFilterError::ContextWindow(text) = error else {
        panic!("the build failure was not a context window block");
    };
    assert!(text.contains("exceeded its context window"), "{text}");
    assert!(text.contains("semantic router build"), "{text}");
}

#[tokio::test]
async fn indexes_tool_reads_the_filter_tool_map() {
    let index = index(None);
    assert!(!index.indexes_tool("weather").await);
    built(&index).await;
    assert!(index.indexes_tool("weather").await);
    assert!(!index.indexes_tool("stocks").await);
}

#[tokio::test]
async fn is_ready_once_the_router_is_built() {
    let index = index(None);
    assert!(!index.is_ready().await);
    built(&index).await;
    assert!(index.is_ready().await);
}

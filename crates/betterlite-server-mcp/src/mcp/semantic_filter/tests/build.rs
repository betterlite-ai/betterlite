use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Barrier;
use tokio::time::timeout;

use super::support::{
    BarrierCatalog, DemoTool, EmptyCatalog, FixedEmbedder, ReplayFailure, StaticCatalog,
    filter_with, gateway_tool, settings,
};

#[tokio::test]
async fn build_indexes_every_registry_tool() {
    let embedder = FixedEmbedder::new(&[
        ("weather tool", &[1.0_f64, 0.0_f64]),
        ("stock tool", &[0.0_f64, 1.0_f64]),
    ]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![
        ("one", vec![gateway_tool("weather", "weather tool")]),
        ("two", vec![gateway_tool("stocks", "stock tool")]),
    ]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let status = filter.status().await;
    assert!(status.router_built);
    assert_eq!(status.context_window_error, None);
    assert_eq!(
        embedder.batches(),
        vec![vec![
            String::from("stock tool"),
            String::from("weather tool"),
        ]]
    );
    let state = filter.state.lock().await;
    let router = state.tool_router.as_ref().unwrap();
    assert_eq!(router.top_k, 5);
    assert_eq!(router.routes.len(), 2);
    drop(state);
}

#[tokio::test]
async fn build_embeds_one_row_per_sync_key_in_key_order() {
    let embedder = FixedEmbedder::new(&[
        ("weather tool", &[1.0_f64, 0.0_f64]),
        ("stock tool", &[0.0_f64, 1.0_f64]),
        ("weather", &[0.5_f64, 0.5_f64]),
    ]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![
        ("one", vec![gateway_tool("weather", "weather tool")]),
        (
            "two",
            vec![
                gateway_tool("weather", "weather tool"),
                gateway_tool("stocks", "stock tool"),
                gateway_tool("weather", "weather"),
            ],
        ),
    ]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    assert_eq!(
        embedder.batches(),
        vec![vec![
            String::from("stock tool"),
            String::from("weather tool"),
            String::from("weather"),
        ]]
    );
    let state = filter.state.lock().await;
    let rows: Vec<(String, Vec<f64>)> = state
        .tool_router
        .as_ref()
        .unwrap()
        .routes
        .iter()
        .map(|route| (route.name.clone(), route.vector.clone()))
        .collect();
    drop(state);
    assert_eq!(
        rows,
        vec![
            (String::from("stocks"), vec![0.0_f64, 1.0_f64]),
            (String::from("weather"), vec![1.0_f64, 0.0_f64]),
            (String::from("weather"), vec![0.5_f64, 0.5_f64]),
        ]
    );
}

// both tools share the key "alpha-lookup: user: details | None | {}", so one row is embedded while the tool map keeps both names
#[tokio::test]
async fn build_keeps_every_name_that_shares_a_sync_key() {
    let embedder = FixedEmbedder::new(&[
        ("details", &[1.0_f64, 0.0_f64]),
        ("user lookup", &[1.0_f64, 0.0_f64]),
    ]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![(
        "one",
        vec![
            gateway_tool("alpha-lookup", "user: details"),
            gateway_tool("alpha-lookup: user", "details"),
        ],
    )]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    assert!(filter.indexes_tool("alpha-lookup").await);
    assert!(filter.indexes_tool("alpha-lookup: user").await);
    let available = vec![DemoTool::new("alpha-lookup", "user: details")];
    let kept = filter
        .filter_tools("user lookup", &available, None)
        .await
        .unwrap();
    assert_eq!(kept, available);
    assert_eq!(
        embedder.batches(),
        vec![
            vec![String::from("details")],
            vec![String::from("user lookup")]
        ]
    );
}

#[tokio::test]
async fn build_fetches_servers_in_parallel() {
    let embedder = FixedEmbedder::new(&[("a tool on this server", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder, settings());
    let catalog = BarrierCatalog {
        ids: vec![String::from("one"), String::from("two")],
        barrier: Arc::new(Barrier::new(2)),
    };
    let built = timeout(
        Duration::from_secs(5),
        filter.build_router_from_mcp_registry(&catalog),
    )
    .await
    .expect("both servers must be fetched at once");
    built.unwrap();
    assert!(filter.status().await.router_built);
}

#[tokio::test]
async fn build_with_an_empty_registry_leaves_no_router() {
    let embedder = FixedEmbedder::new(&[]);
    let filter = filter_with(embedder.clone(), settings());
    filter
        .build_router_from_mcp_registry(&EmptyCatalog)
        .await
        .unwrap();
    assert!(!filter.status().await.router_built);
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn build_with_no_tools_leaves_no_router() {
    let embedder = FixedEmbedder::new(&[]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", Vec::new())]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    assert!(!filter.status().await.router_built);
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn build_with_an_empty_registry_clears_a_previous_router() {
    let embedder = FixedEmbedder::new(&[("weather tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder, settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", "weather tool")])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    assert!(filter.status().await.router_built);
    filter
        .build_router_from_mcp_registry(&EmptyCatalog)
        .await
        .unwrap();
    assert!(!filter.status().await.router_built);
}

#[tokio::test]
async fn build_with_no_tools_clears_a_previous_router() {
    let embedder = FixedEmbedder::new(&[("weather tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder, settings());
    let full = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", "weather tool")])]);
    filter.build_router_from_mcp_registry(&full).await.unwrap();
    assert!(filter.status().await.router_built);
    let empty = StaticCatalog::new(vec![("one", Vec::new())]);
    filter.build_router_from_mcp_registry(&empty).await.unwrap();
    assert!(!filter.status().await.router_built);
}

#[tokio::test]
async fn build_continues_after_a_server_without_tools() {
    let embedder = FixedEmbedder::new(&[("weather tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder, settings());
    let catalog = StaticCatalog::new(vec![
        ("empty", Vec::new()),
        ("one", vec![gateway_tool("weather", "weather tool")]),
    ]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let state = filter.state.lock().await;
    let router = state.tool_router.as_ref().unwrap();
    assert_eq!(router.routes.len(), 1);
    assert_eq!(router.routes.first().unwrap().name, "weather");
    drop(state);
}

#[tokio::test]
async fn build_stores_a_context_window_error() {
    let failure = "This model's maximum context length is 8192 tokens";
    let embedder = FixedEmbedder::failing(
        &[],
        "weather tool",
        ReplayFailure::Other(String::from(failure)),
    );
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", "weather tool")])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let status = filter.status().await;
    assert!(!status.router_built);
    assert_eq!(status.context_window_error.as_deref(), Some(failure));
    assert_eq!(embedder.batches(), vec![vec![String::from("weather tool")]]);
}

#[tokio::test]
async fn build_clears_a_stored_context_window_error_on_success() {
    let failure = "input tokens exceed the configured limit";
    let embedder = FixedEmbedder::failing(
        &[("second tool", &[1.0_f64, 0.0_f64])],
        "first tool",
        ReplayFailure::Other(String::from(failure)),
    );
    let filter = filter_with(embedder, settings());
    let failing = StaticCatalog::new(vec![("one", vec![gateway_tool("first", "first tool")])]);
    filter
        .build_router_from_mcp_registry(&failing)
        .await
        .unwrap();
    assert_eq!(
        filter.status().await.context_window_error.as_deref(),
        Some(failure)
    );
    let succeeding = StaticCatalog::new(vec![("two", vec![gateway_tool("second", "second tool")])]);
    filter
        .build_router_from_mcp_registry(&succeeding)
        .await
        .unwrap();
    let status = filter.status().await;
    assert!(status.router_built);
    assert_eq!(status.context_window_error, None);
}

#[tokio::test]
async fn build_returns_a_non_context_error_and_clears_the_router() {
    let embedder = FixedEmbedder::failing(
        &[],
        "weather tool",
        ReplayFailure::Other(String::from("provider is down")),
    );
    let filter = filter_with(embedder, settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", "weather tool")])]);
    let error = filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("provider is down"));
    let status = filter.status().await;
    assert!(!status.router_built);
    assert_eq!(status.context_window_error, None);
}

#[tokio::test]
async fn build_uses_the_tool_name_when_the_description_is_missing() {
    let mut tool = gateway_tool("weather", "");
    tool.description = None;
    let embedder = FixedEmbedder::new(&[("weather", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![tool])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    assert_eq!(embedder.batches(), vec![vec![String::from("weather")]]);
    let state = filter.state.lock().await;
    let router = state.tool_router.as_ref().unwrap();
    assert_eq!(router.routes.first().unwrap().name, "weather");
    drop(state);
}

#[tokio::test]
async fn build_keeps_an_empty_description() {
    let embedder = FixedEmbedder::new(&[("", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", "")])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    assert_eq!(embedder.batches(), vec![vec![String::new()]]);
    assert!(filter.status().await.router_built);
}

#[tokio::test]
async fn build_failure_forgets_the_previous_index() {
    let embedder = FixedEmbedder::failing(
        &[
            ("weather tool", &[1.0_f64, 0.0_f64]),
            ("stock tool", &[0.0_f64, 1.0_f64]),
            ("weather today", &[1.0_f64, 0.0_f64]),
        ],
        "broken tool",
        ReplayFailure::Other(String::from("provider is down")),
    );
    let filter = filter_with(embedder, settings());
    let first = StaticCatalog::new(vec![(
        "one",
        vec![
            gateway_tool("weather", "weather tool"),
            gateway_tool("stocks", "stock tool"),
        ],
    )]);
    filter.build_router_from_mcp_registry(&first).await.unwrap();
    let broken = StaticCatalog::new(vec![("two", vec![gateway_tool("broken", "broken tool")])]);
    filter
        .build_router_from_mcp_registry(&broken)
        .await
        .unwrap_err();
    assert!(!filter.status().await.router_built);
    let available = vec![
        DemoTool::new("weather", "weather tool"),
        DemoTool::new("stocks", "stock tool"),
    ];
    let filtered = filter
        .filter_tools("weather today", &available, None)
        .await
        .unwrap();
    assert_eq!(filtered, vec![available[0].clone()]);
    assert!(filter.status().await.router_built);
}

#[test]
fn debug_lists_the_configured_filter_fields() {
    let filter = filter_with(FixedEmbedder::new(&[]), settings());
    let shown = format!("{filter:?}");
    assert!(shown.contains("SemanticMCPToolFilter"));
    assert!(shown.contains("embedding_model: \"test-embedding\""));
    assert!(shown.contains("top_k: 10"));
    assert!(shown.contains("similarity_threshold: 0.3"));
    assert!(shown.contains("prefix_separator: \"-\""));
}

#[test]
fn settings_returns_the_configured_values() {
    let mut configured = settings();
    configured.top_k = 3;
    configured.similarity_threshold = 0.7_f64;
    configured.enabled = false;
    let filter = filter_with(FixedEmbedder::new(&[]), configured.clone());
    assert_eq!(filter.settings, configured);
}

#[tokio::test]
async fn build_rejects_a_response_with_the_wrong_vector_count() {
    let embedder = FixedEmbedder::dropping(
        &[
            ("weather tool", &[1.0_f64, 0.0_f64]),
            ("stock tool", &[0.0_f64, 1.0_f64]),
        ],
        1,
    );
    let filter = filter_with(embedder, settings());
    let catalog = StaticCatalog::new(vec![(
        "one",
        vec![
            gateway_tool("weather", "weather tool"),
            gateway_tool("stocks", "stock tool"),
        ],
    )]);
    let error = filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "embedding model returned 1 vectors for 2 texts"
    );
    assert!(!filter.status().await.router_built);
}

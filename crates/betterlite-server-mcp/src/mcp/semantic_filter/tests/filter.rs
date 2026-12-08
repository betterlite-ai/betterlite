use super::support::{
    DemoTool, EmptyCatalog, FixedEmbedder, ReplayFailure, StaticCatalog, filter_with, gateway_tool,
    settings,
};

use crate::mcp::semantic_filter::error::FilterStage;

const WEATHER: &str = "get the weather forecast";
const STOCKS: &str = "get stock quotes";
const TRANSLATE: &str = "translate text";
const QUERY: &str = "weather today";
const UNRELATED: &str = "unrelated question";

fn available() -> Vec<DemoTool> {
    vec![
        DemoTool::new("stocks", STOCKS),
        DemoTool::new("weather", WEATHER),
        DemoTool::new("translate", TRANSLATE),
    ]
}

fn vectors() -> Vec<(&'static str, &'static [f64])> {
    vec![
        (STOCKS, &[0.6_f64, 0.8_f64]),
        (WEATHER, &[1.0_f64, 0.0_f64]),
        (TRANSLATE, &[0.0_f64, 1.0_f64]),
        (QUERY, &[1.0_f64, 0.0_f64]),
        (UNRELATED, &[-1.0_f64, 0.0_f64]),
    ]
}

#[tokio::test]
async fn filter_returns_all_tools_when_disabled() {
    let mut configured = settings();
    configured.enabled = false;
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder.clone(), configured);
    let tools = available();
    let result = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(result, tools);
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn filter_returns_all_tools_when_none_are_available() {
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder.clone(), settings());
    let tools: Vec<DemoTool> = Vec::new();
    let result = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert!(result.is_empty());
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn filter_returns_all_tools_for_a_blank_query() {
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder.clone(), settings());
    let tools = available();
    let result = filter.filter_tools("   ", &tools, None).await.unwrap();
    assert_eq!(result, tools);
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn filter_raises_a_stored_build_error_before_a_blank_query() {
    let failure = "This model's maximum context length is 4096 tokens";
    let embedder =
        FixedEmbedder::failing(&[], WEATHER, ReplayFailure::Other(String::from(failure)));
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("weather", WEATHER)])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let tools = available();
    let error = filter.filter_tools("", &tools, None).await.unwrap_err();
    assert_eq!(error.stage, FilterStage::Build);
    assert_eq!(error.original_error, failure);
    assert!(
        error
            .to_string()
            .contains("while embedding the MCP tool descriptions during semantic router build.")
    );
    assert_eq!(embedder.batches(), vec![vec![String::from(WEATHER)]]);
}

#[tokio::test]
async fn filter_orders_matches_by_similarity_and_respects_the_limit() {
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder.clone(), settings());
    let tools = available();
    let filtered = filter.filter_tools(QUERY, &tools, Some(2)).await.unwrap();
    assert_eq!(filtered, vec![tools[1].clone(), tools[0].clone()]);
    assert_eq!(
        embedder.batches(),
        vec![
            vec![
                String::from(STOCKS),
                String::from(WEATHER),
                String::from(TRANSLATE),
            ],
            vec![String::from(QUERY)],
        ]
    );
    assert_eq!(
        filter
            .state
            .lock()
            .await
            .tool_router
            .as_ref()
            .unwrap()
            .top_k,
        10
    );
}

#[tokio::test]
async fn filter_never_lowers_the_router_top_k() {
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder, settings());
    let tools = available();
    filter.filter_tools(QUERY, &tools, Some(2)).await.unwrap();
    let top_one = filter.filter_tools(QUERY, &tools, Some(1)).await.unwrap();
    assert_eq!(top_one, vec![tools[1].clone()]);
    assert_eq!(
        filter
            .state
            .lock()
            .await
            .tool_router
            .as_ref()
            .unwrap()
            .top_k,
        10
    );
    let top_ten = filter.filter_tools(QUERY, &tools, Some(10)).await.unwrap();
    assert_eq!(top_ten, vec![tools[1].clone(), tools[0].clone()]);
}

#[tokio::test]
async fn filter_limits_to_the_configured_top_k() {
    let mut configured = settings();
    configured.top_k = 2;
    let embedder = FixedEmbedder::new(&[
        ("best tool", &[1.0_f64, 0.0_f64]),
        ("middle tool", &[0.8_f64, 0.6_f64]),
        ("worst tool", &[0.6_f64, 0.8_f64]),
        (QUERY, &[1.0_f64, 0.0_f64]),
    ]);
    let filter = filter_with(embedder, configured);
    let tools = vec![
        DemoTool::new("best", "best tool"),
        DemoTool::new("middle", "middle tool"),
        DemoTool::new("worst", "worst tool"),
    ];
    let filtered = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(filtered, vec![tools[0].clone(), tools[1].clone()]);
}

#[tokio::test]
async fn filter_top_k_override_raises_the_router_top_k() {
    let mut configured = settings();
    configured.top_k = 1;
    let embedder = FixedEmbedder::new(&[
        ("best tool", &[1.0_f64, 0.0_f64]),
        ("middle tool", &[0.8_f64, 0.6_f64]),
        ("worst tool", &[0.6_f64, 0.8_f64]),
        (QUERY, &[1.0_f64, 0.0_f64]),
    ]);
    let filter = filter_with(embedder, configured);
    let tools = vec![
        DemoTool::new("best", "best tool"),
        DemoTool::new("middle", "middle tool"),
        DemoTool::new("worst", "worst tool"),
    ];
    let filtered = filter.filter_tools(QUERY, &tools, Some(3)).await.unwrap();
    assert_eq!(filtered.len(), 3);
    assert_eq!(
        filter
            .state
            .lock()
            .await
            .tool_router
            .as_ref()
            .unwrap()
            .top_k,
        3
    );
}

#[tokio::test]
async fn filter_with_a_zero_override_keeps_only_the_best_match() {
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder, settings());
    let tools = available();
    let filtered = filter.filter_tools(QUERY, &tools, Some(0)).await.unwrap();
    assert_eq!(filtered, vec![tools[1].clone()]);
}

#[tokio::test]
async fn filter_returns_all_tools_when_nothing_matches() {
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder, settings());
    let tools = available();
    let result = filter.filter_tools(UNRELATED, &tools, None).await.unwrap();
    assert_eq!(result, tools);
}

#[tokio::test]
async fn filter_passes_every_route_on_a_zero_threshold() {
    let mut configured = settings();
    configured.similarity_threshold = 0.0_f64;
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder, configured);
    let tools = available();
    let filtered = filter.filter_tools(UNRELATED, &tools, None).await.unwrap();
    assert_eq!(
        filtered,
        vec![tools[2].clone(), tools[0].clone(), tools[1].clone()]
    );
}

#[tokio::test]
async fn filter_accepts_a_score_equal_to_the_threshold() {
    let mut configured = settings();
    configured.similarity_threshold = 1.0_f64;
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder, configured);
    let tools = available();
    let filtered = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(filtered, vec![tools[1].clone()]);
}

#[tokio::test]
async fn filter_rejects_a_score_below_the_threshold() {
    let mut configured = settings();
    configured.similarity_threshold = 1.000_000_1_f64;
    let embedder = FixedEmbedder::new(&vectors());
    let filter = filter_with(embedder, configured);
    let tools = available();
    let result = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(result, tools);
}

#[tokio::test]
async fn filter_returns_all_tools_when_no_tool_has_a_name() {
    let failure = "input tokens exceed the configured limit";
    let embedder = FixedEmbedder::failing(
        &[(WEATHER, &[1.0_f64, 0.0_f64])],
        "context query",
        ReplayFailure::Other(String::from(failure)),
    );
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("", WEATHER)])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let tools = vec![DemoTool::new("", WEATHER)];
    let result = filter
        .filter_tools("context query", &tools, None)
        .await
        .unwrap();
    assert_eq!(result, tools);
    assert_eq!(embedder.batches(), vec![vec![String::from(WEATHER)]]);
}

#[tokio::test]
async fn filter_raises_a_request_stage_context_window_error() {
    let failure = "input tokens exceed the configured limit";
    let embedder = FixedEmbedder::failing(
        &[(WEATHER, &[1.0_f64, 0.0_f64])],
        "context query",
        ReplayFailure::Other(String::from(failure)),
    );
    let filter = filter_with(embedder.clone(), settings());
    let tools = vec![DemoTool::new("weather", WEATHER)];
    let error = filter
        .filter_tools("context query", &tools, None)
        .await
        .unwrap_err();
    assert_eq!(error.stage, FilterStage::Request);
    assert_eq!(error.original_error, failure);
    assert!(
        error
            .to_string()
            .contains("while embedding the user query or the MCP tool descriptions being indexed.")
    );
    let status = filter.status().await;
    assert!(status.router_built);
    assert_eq!(status.context_window_error, None);
}

#[tokio::test]
async fn filter_returns_all_tools_on_a_non_context_query_failure() {
    let embedder = FixedEmbedder::failing(
        &[(WEATHER, &[1.0_f64, 0.0_f64]), (QUERY, &[1.0_f64, 0.0_f64])],
        "broken query",
        ReplayFailure::Other(String::from("provider is down")),
    );
    let filter = filter_with(embedder, settings());
    let tools = vec![DemoTool::new("weather", WEATHER)];
    let result = filter
        .filter_tools("broken query", &tools, None)
        .await
        .unwrap();
    assert_eq!(result, tools);
    let later = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(later, tools);
    assert_eq!(filter.status().await.context_window_error, None);
}

#[tokio::test]
async fn filter_rejects_a_query_embedding_response_with_the_wrong_vector_count() {
    let embedder = FixedEmbedder::duplicating(&vectors(), QUERY);
    let filter = filter_with(embedder, settings());
    let tools = available();
    let result = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(result, tools);
}

#[tokio::test]
async fn filter_keeps_the_index_when_a_later_tool_fails_to_index() {
    let embedder = FixedEmbedder::new(&[
        (WEATHER, &[1.0_f64, 0.0_f64]),
        (STOCKS, &[0.6_f64, 0.8_f64]),
        (QUERY, &[1.0_f64, 0.0_f64]),
    ]);
    let filter = filter_with(embedder, settings());
    let indexed = vec![
        DemoTool::new("weather", WEATHER),
        DemoTool::new("stocks", STOCKS),
    ];
    let first = filter.filter_tools(QUERY, &indexed, None).await.unwrap();
    assert_eq!(first, vec![indexed[0].clone(), indexed[1].clone()]);
    let mut expanded = indexed.clone();
    expanded.push(DemoTool::new("new", "new tool"));
    let failed = filter.filter_tools(QUERY, &expanded, None).await.unwrap();
    assert_eq!(failed, expanded);
    let later = filter.filter_tools(QUERY, &indexed, None).await.unwrap();
    assert_eq!(later, vec![indexed[0].clone(), indexed[1].clone()]);
    assert!(filter.status().await.router_built);
}

#[tokio::test]
async fn filter_returns_all_tools_when_the_router_is_gone_but_the_names_remain() {
    let embedder = FixedEmbedder::new(&[
        (WEATHER, &[1.0_f64, 0.0_f64]),
        (STOCKS, &[0.6_f64, 0.8_f64]),
        (QUERY, &[1.0_f64, 0.0_f64]),
    ]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![(
        "one",
        vec![
            gateway_tool("weather", WEATHER),
            gateway_tool("stocks", STOCKS),
        ],
    )]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    filter
        .build_router_from_mcp_registry(&EmptyCatalog)
        .await
        .unwrap();
    let tools = vec![
        DemoTool::new("stocks", STOCKS),
        DemoTool::new("weather", WEATHER),
    ];
    let result = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(result, tools);
    assert_eq!(embedder.batches().len(), 1);
}

#[tokio::test]
async fn filter_preserves_the_client_facing_tool_name() {
    let embedder = FixedEmbedder::new(&[
        ("client weather tool", &[1.0_f64, 0.0_f64]),
        ("client stock tool", &[0.0_f64, 1.0_f64]),
        (QUERY, &[1.0_f64, 0.0_f64]),
    ]);
    let filter = filter_with(embedder, settings());
    let tools = vec![
        DemoTool::new("client_weather-forecast", "client weather tool"),
        DemoTool::new("client_stock-quotes", "client stock tool"),
    ];
    let filtered = filter.filter_tools(QUERY, &tools, None).await.unwrap();
    assert_eq!(filtered, vec![tools[0].clone()]);
    assert_eq!(filtered[0].name, "client_weather-forecast");
}

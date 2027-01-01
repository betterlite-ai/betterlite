use super::support::{
    DemoTool, FixedEmbedder, ReplayFailure, StaticCatalog, filter_with, gateway_tool,
    poll_pending_once, settings,
};

use crate::mcp::semantic_filter::error::SemanticFilterError;
use crate::mcp::semantic_filter::runtime::ensure_tools_indexed;

#[tokio::test]
async fn ensure_skips_when_every_tool_is_indexed() {
    let embedder = FixedEmbedder::new(&[
        ("first tool", &[1.0_f64, 0.0_f64]),
        ("second tool", &[0.0_f64, 1.0_f64]),
    ]);
    let filter = filter_with(embedder.clone(), settings());
    let available = vec![
        DemoTool::new("one", "first tool"),
        DemoTool::new("two", "second tool"),
    ];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    ensure_tools_indexed(&filter, &available).await.unwrap();
    assert_eq!(
        embedder.batches(),
        vec![vec![
            String::from("first tool"),
            String::from("second tool"),
        ]]
    );
}

#[tokio::test]
async fn ensure_rechecks_missing_tools_after_waiting_for_the_lock() {
    let embedder = FixedEmbedder::new(&[("first tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), settings());
    let available = vec![DemoTool::new("one", "first tool")];
    let guard = filter.index_sync_lock.lock().await;
    let mut indexing = Box::pin(ensure_tools_indexed(&filter, &available));
    assert!(poll_pending_once(indexing.as_mut()).await);
    let mut state = filter.state.lock().await;
    state.tool_names.insert(String::from("one"));
    drop(state);
    drop(guard);
    indexing.await.unwrap();
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn ensure_adopts_the_configured_top_k_for_a_new_router() {
    let mut configured = settings();
    configured.top_k = 3;
    let embedder = FixedEmbedder::new(&[("first tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder, configured);
    let available = vec![DemoTool::new("one", "first tool")];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    let state = filter.state.lock().await;
    assert_eq!(state.tool_router.as_ref().unwrap().top_k, 3);
}

#[tokio::test]
async fn ensure_rejects_zero_top_k_without_a_router() {
    let mut configured = settings();
    configured.top_k = 0;
    let embedder = FixedEmbedder::new(&[("first tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), configured);
    let available = vec![DemoTool::new("one", "first tool")];
    let error = ensure_tools_indexed(&filter, &available).await.unwrap_err();
    assert_eq!(error.to_string(), "top_k needs to be >= 1, but was: 0.");
    assert!(embedder.batches().is_empty());
}

#[tokio::test]
async fn ensure_accepts_zero_top_k_with_an_existing_router() {
    let embedder = FixedEmbedder::new(&[
        ("old tool", &[1.0_f64, 0.0_f64]),
        ("new tool", &[0.0_f64, 1.0_f64]),
    ]);
    let mut filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("old", "old tool")])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    filter.settings.top_k = 0;
    let available = vec![
        DemoTool::new("old", "old tool"),
        DemoTool::new("new", "new tool"),
    ];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    assert_eq!(
        embedder.batches(),
        vec![
            vec![String::from("old tool")],
            vec![String::from("new tool")],
        ]
    );
    let state = filter.state.lock().await;
    let router = state.tool_router.as_ref().unwrap();
    assert_eq!(router.top_k, 5);
    assert_eq!(router.routes.len(), 2);
    drop(state);
}

#[tokio::test]
async fn ensure_indexes_only_missing_tools() {
    let embedder = FixedEmbedder::new(&[
        ("old tool", &[1.0_f64, 0.0_f64]),
        ("new tool", &[0.0_f64, 1.0_f64]),
    ]);
    let filter = filter_with(embedder.clone(), settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("old", "old tool")])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let available = vec![
        DemoTool::new("old", "old tool"),
        DemoTool::new("new", "new tool"),
    ];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    assert_eq!(
        embedder.batches(),
        vec![
            vec![String::from("old tool")],
            vec![String::from("new tool")],
        ]
    );
}

#[tokio::test]
async fn ensure_uses_the_last_duplicate_description() {
    let embedder = FixedEmbedder::new(&[("second tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), settings());
    let available = vec![
        DemoTool::new("one", "first tool"),
        DemoTool::new("one", "second tool"),
    ];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    assert_eq!(embedder.batches(), vec![vec![String::from("second tool")]]);
    let state = filter.state.lock().await;
    assert_eq!(state.tool_router.as_ref().unwrap().routes.len(), 1);
}

#[tokio::test]
async fn ensure_skips_tools_without_a_name() {
    let embedder = FixedEmbedder::new(&[]);
    let filter = filter_with(embedder.clone(), settings());
    let available = vec![DemoTool::new("", "first tool")];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    assert!(embedder.batches().is_empty());
    assert!(!filter.status().await.router_built);
}

#[tokio::test]
async fn ensure_uses_the_tool_name_when_the_description_is_missing() {
    let embedder = FixedEmbedder::new(&[("bare", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), settings());
    let available = vec![DemoTool {
        name: String::from("bare"),
        description: None,
    }];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    assert_eq!(embedder.batches(), vec![vec![String::from("bare")]]);
}

#[tokio::test]
async fn ensure_propagates_a_non_context_embedding_error() {
    let embedder = FixedEmbedder::failing(
        &[],
        "first tool",
        ReplayFailure::Other(String::from("provider is down")),
    );
    let filter = filter_with(embedder, settings());
    let available = vec![DemoTool::new("one", "first tool")];
    let error = ensure_tools_indexed(&filter, &available).await.unwrap_err();
    assert!(error.to_string().contains("provider is down"));
    let status = filter.status().await;
    assert!(!status.router_built);
    assert_eq!(status.context_window_error, None);
}

#[tokio::test]
async fn ensure_keeps_the_existing_router_after_a_failed_add() {
    let embedder = FixedEmbedder::failing(
        &[("old tool", &[1.0_f64, 0.0_f64])],
        "new tool",
        ReplayFailure::Http {
            status_code: 500,
            detail: String::from("provider is down"),
        },
    );
    let filter = filter_with(embedder, settings());
    let catalog = StaticCatalog::new(vec![("one", vec![gateway_tool("old", "old tool")])]);
    filter
        .build_router_from_mcp_registry(&catalog)
        .await
        .unwrap();
    let available = vec![
        DemoTool::new("old", "old tool"),
        DemoTool::new("new", "new tool"),
    ];
    let error = ensure_tools_indexed(&filter, &available).await.unwrap_err();
    assert!(error.to_string().contains("provider is down"));
    let state = filter.state.lock().await;
    let router = state.tool_router.as_ref().unwrap();
    assert_eq!(router.routes.len(), 1);
    drop(state);
}

#[tokio::test]
async fn ensure_returns_before_the_lock_when_nothing_is_missing() {
    let embedder = FixedEmbedder::new(&[("first tool", &[1.0_f64, 0.0_f64])]);
    let filter = filter_with(embedder.clone(), settings());
    let available = vec![
        DemoTool::new("one", "first tool"),
        DemoTool::new("", "nameless tool"),
    ];
    ensure_tools_indexed(&filter, &available).await.unwrap();
    let guard = filter.index_sync_lock.lock().await;
    let mut call = Box::pin(ensure_tools_indexed(&filter, &available));
    assert!(!poll_pending_once(call.as_mut()).await);
    drop(guard);
}

#[tokio::test]
async fn ensure_rejects_a_response_with_the_wrong_vector_count() {
    let embedder = FixedEmbedder::dropping(
        &[
            ("first tool", &[1.0_f64, 0.0_f64]),
            ("second tool", &[0.0_f64, 1.0_f64]),
        ],
        1,
    );
    let filter = filter_with(embedder, settings());
    let available = vec![
        DemoTool::new("one", "first tool"),
        DemoTool::new("two", "second tool"),
    ];
    let error = ensure_tools_indexed(&filter, &available).await.unwrap_err();
    assert!(matches!(
        error,
        SemanticFilterError::VectorCount {
            expected: 2,
            returned: 1
        }
    ));
    assert!(!filter.status().await.router_built);
}

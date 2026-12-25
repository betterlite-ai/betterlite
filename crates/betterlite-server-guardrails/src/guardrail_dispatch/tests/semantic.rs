use std::sync::Arc;

use betterlite_guardrails::guardrail_registry::classes::{ClassBuildError, SemanticIndexError};
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::builder::SemanticRouterBuilder as _;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::route::Route;
use betterlite_guardrails::semantic_guard_hook::scoring::{RouteChoice, SemanticRouteScorer as _};

use super::super::error::SemanticError;
use super::super::semantic::{EmbedderSlot, RouterSemanticBuilder};
use super::Embeddings;

fn route(texts: &[&str], threshold: f64) -> Route {
    Route {
        name: "blocked".to_owned(),
        description: String::new(),
        utterances: texts.iter().map(|text| (*text).to_owned()).collect(),
        score_threshold: threshold,
    }
}

#[tokio::test]
async fn semantic_late_embedder() {
    let slot = EmbedderSlot::new();
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    let routes = vec![route(&["example"], 0.75)];
    let Err(error) = builder.build(routes.clone(), 0.75).await else {
        panic!("missing router was accepted");
    };
    assert_eq!(
        error.to_string(),
        "SemanticGuard requires llm_router for embeddings. Configure a model_list with an embedding model."
    );
    let embedder = Arc::new(Embeddings::default());
    slot.set(Arc::<Embeddings>::clone(&embedder))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    let Err(_duplicate) = slot.set(Arc::new(Embeddings::default())) else {
        panic!("a second embedder replaced the first");
    };
    let scorer = builder.build(routes, 0.75).await.unwrap();
    assert!(scorer.score("orthogonal").await.unwrap().is_empty());
    assert_eq!(
        scorer.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(1.0_f64),
        }]
    );
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [
            vec!["test"],
            vec!["example"],
            vec!["orthogonal"],
            vec!["hit"]
        ]
    );
}

#[tokio::test]
async fn semantic_route_mean() {
    let slot = EmbedderSlot::new_with(Some(Arc::new(Embeddings::default())));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    let texts = ["example", "orthogonal", "example"];
    let boundary = builder.build(vec![route(&texts, 0.5)], 0.9).await.unwrap();
    assert_eq!(
        boundary.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(0.5_f64),
        }]
    );
    let above = builder.build(vec![route(&texts, 0.51)], 0.1).await.unwrap();
    assert!(above.score("hit").await.unwrap().is_empty());
    let window = builder
        .build(
            vec![route(&["a", "b", "c", "d", "e", "orthogonal"], 1.0)],
            0.1,
        )
        .await
        .unwrap();
    assert_eq!(
        window.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(1.0_f64),
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn semantic_failures() {
    let slot = EmbedderSlot::new_with(Some(Arc::new(Embeddings::default())));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    assert!(matches!(
        builder.build(vec![route(&["missing"], 0.5)], 0.5).await,
        Err(SemanticError::Count {
            expected: 1,
            found: 0
        })
    ));
    assert!(matches!(
        builder.build(vec![route(&["bad"], 0.5)], 0.5).await,
        Err(SemanticError::Vectors(_))
    ));
    assert!(matches!(
        builder.build(vec![route(&["normal"], 0.5)], f64::NAN).await,
        Err(SemanticError::Index(SemanticIndexError::Threshold))
    ));
    let router = builder
        .build(vec![route(&["normal"], 0.5)], 0.5)
        .await
        .unwrap();
    let error = router.score("error").await.unwrap_err();
    assert_eq!(error.to_string(), "semantic guard embedding failed");
    assert!(matches!(
        router.score("stall").await,
        Err(SemanticError::Timeout(_))
    ));
    assert!(matches!(
        router.score("bad").await,
        Err(SemanticError::Vectors(_))
    ));
}

#[tokio::test]
async fn semantic_winner_score() {
    let slot = EmbedderSlot::new_with(Some(Arc::new(Embeddings::default())));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    let mut other = route(&["orthogonal"], 0.1);
    other.name = "other".to_owned();
    let router = builder
        .build(vec![other, route(&["example"], 0.75)], 0.5)
        .await
        .unwrap();
    assert_eq!(
        router.score("orthogonal").await.unwrap(),
        [RouteChoice {
            name: Some("other".to_owned()),
            similarity_score: Some(1.0_f64),
        }]
    );
}

#[tokio::test]
async fn semantic_empty_utterances() {
    let embedder = Arc::new(Embeddings::default());
    let slot = EmbedderSlot::new_with(Some(Arc::<Embeddings>::clone(&embedder)));
    let builder = RouterSemanticBuilder {
        slot: &slot,
        embedding_model: "guard-model",
    };
    assert!(matches!(
        builder.build(vec![route(&[], f64::INFINITY)], 0.5).await,
        Err(SemanticError::Index(SemanticIndexError::Threshold))
    ));
    let router = builder.build(vec![route(&[], 0.5)], 0.5).await.unwrap();
    assert!(router.score("ordinary text").await.unwrap().is_empty());
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [vec!["test"], vec!["ordinary text"]]
    );
}

#[test]
fn semantic_index_preserves_json_error_without_displaying_input() {
    let error = serde_json::from_str::<usize>(r#""private-value""#).unwrap_err();
    let failure = ClassBuildError::from(SemanticIndexError::Encode(error));
    assert_eq!(failure.to_string(), "invalid semantic route index");
    let ClassBuildError::InvalidIndex(SemanticIndexError::Encode(source)) = failure else {
        panic!("expected a serialization error");
    };
    assert!(source.is_data());
    assert!(source.to_string().contains("private-value"));
}

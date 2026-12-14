#![cfg(test)]

use std::future::pending;
use std::sync::{Arc, Mutex};

use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::builder::SemanticRouterBuilder as _;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::route::Route;
use betterlite_guardrails::semantic_guard_hook::scoring::{RouteChoice, SemanticRouteScorer as _};
use betterlite_semantic::{EmbedError, Vector};
use futures_util::future::BoxFuture;

use super::semantic::{EmbedderSlot, GuardEmbedder, RouterSemanticBuilder, SemanticError};

#[derive(Default)]
struct Embeddings {
    batches: Mutex<Vec<Vec<String>>>,
}

impl GuardEmbedder for Embeddings {
    fn embed<'call>(
        &'call self,
        model: &'call str,
        texts: &'call [String],
    ) -> BoxFuture<'call, Result<Vec<Vector>, EmbedError>> {
        Box::pin(async move {
            assert_eq!(model, "guard-model");
            self.batches.lock().unwrap().push(texts.to_vec());
            let mut vectors = Vec::new();
            for text in texts {
                vectors.push(match text.as_str() {
                    "orthogonal" => vec![0.0, 1.0],
                    "missing" => return Ok(Vec::new()),
                    "bad" => vec![0.0, 0.0],
                    "error" => return Err(EmbedError::Other("private details".to_owned())),
                    "stall" => return pending().await,
                    _ => vec![1.0, 0.0],
                });
            }
            Ok(vectors)
        })
    }
}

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
    assert!(slot.set(Arc::new(Embeddings::default())).is_err());
    let router = builder.build(routes, 0.75).await.unwrap();
    assert!(router.score("orthogonal").await.unwrap().is_empty());
    assert_eq!(
        router.score("hit").await.unwrap(),
        [RouteChoice {
            name: Some("blocked".to_owned()),
            similarity_score: Some(1.0),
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
            similarity_score: Some(0.5),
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
            similarity_score: Some(1.0),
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
        Err(SemanticError::Threshold)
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
            similarity_score: Some(1.0),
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
        Err(SemanticError::Threshold)
    ));
    let router = builder.build(vec![route(&[], 0.5)], 0.5).await.unwrap();
    assert!(router.score("ordinary text").await.unwrap().is_empty());
    assert_eq!(
        *embedder.batches.lock().unwrap(),
        [vec!["test"], vec!["ordinary text"]]
    );
}

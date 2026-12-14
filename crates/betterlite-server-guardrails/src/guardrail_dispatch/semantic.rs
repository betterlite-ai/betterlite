use std::sync::Arc;

use async_trait::async_trait;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::builder::SemanticRouterBuilder;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::route::Route;
use betterlite_guardrails::semantic_guard_hook::init::SemanticGuardInitError;
use betterlite_guardrails::semantic_guard_hook::scoring::{RouteChoice, SemanticRouteScorer};
use betterlite_router::semantic_math::{MathError, cosine_similarity, mean, validate_documents};
use betterlite_router::semantic_router::index::{RouteIndexError, parse_inline};
use betterlite_router::semantic_router::select::{BuiltEntry, TOP_K, select};
use betterlite_router::semantic_router::service::EMBEDDING_TIMEOUT;
use betterlite_semantic::{EmbedError, Vector};
use futures_util::future::BoxFuture;
use serde::Serialize;
use tokio::sync::OnceCell;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

pub trait GuardEmbedder: Send + Sync {
    fn embed<'call>(
        &'call self,
        model: &'call str,
        texts: &'call [String],
    ) -> BoxFuture<'call, Result<Vec<Vector>, EmbedError>>;
}

pub type EmbedderSlot = OnceCell<Arc<dyn GuardEmbedder>>;

pub struct RouterSemanticBuilder<'slot> {
    pub slot: &'slot EmbedderSlot,
    pub embedding_model: &'slot str,
}

pub struct GuardRouter {
    entries: Vec<BuiltEntry>,
    model: String,
    embedder: Arc<dyn GuardEmbedder>,
}

#[derive(Debug, thiserror::Error)]
pub enum SemanticError {
    #[error(transparent)]
    Setup(#[from] SemanticGuardInitError),
    #[error("semantic guard threshold must be finite")]
    Threshold,
    #[error("cannot encode semantic guard routes")]
    Encode(#[from] serde_json::Error),
    #[error("cannot index semantic guard routes")]
    Index(#[from] RouteIndexError),
    #[error("semantic guard embedding failed")]
    Embedding(#[from] EmbedError),
    #[error("semantic guard embedding timed out")]
    Timeout(#[from] Elapsed),
    #[error("expected {expected} embedding vectors but received {found}")]
    Count { expected: usize, found: usize },
    #[error("invalid semantic guard embedding: {0}")]
    Vectors(#[from] MathError),
}

#[derive(Serialize)]
struct RouteConfig {
    routes: Vec<Route>,
}

#[async_trait]
impl SemanticRouterBuilder for RouterSemanticBuilder<'_> {
    type Router = GuardRouter;
    type Error = SemanticError;

    async fn build(
        &self,
        routes: Vec<Route>,
        global_threshold: f64,
    ) -> Result<Self::Router, Self::Error> {
        let embedder = self
            .slot
            .get()
            .ok_or(SemanticGuardInitError::MissingRouter)?;
        // Route::from_definition already applied the global fallback to every unset threshold.
        if !global_threshold.is_finite()
            || routes
                .iter()
                .any(|route| !route.score_threshold.is_finite())
        {
            return Err(SemanticError::Threshold);
        }
        let index = parse_inline(&serde_json::to_string(&RouteConfig { routes })?)?;
        let mut scorer = GuardRouter {
            entries: Vec::with_capacity(index.rows.len()),
            model: self.embedding_model.to_owned(),
            embedder: Arc::clone(embedder),
        };
        // The local index probes the encoder width before synchronizing the utterances.
        let _probe = scorer.batch(&["test".to_owned()]).await?;
        if !index.rows.is_empty() {
            let texts: Vec<_> = index.rows.iter().map(|row| row.text.clone()).collect();
            let vectors = scorer.batch(&texts).await?;
            validate_documents(&vectors)?;
            for (row, vector) in index.rows.into_iter().zip(vectors) {
                scorer.entries.push(BuiltEntry {
                    route: row.route,
                    threshold: row.threshold,
                    vector,
                });
            }
        }
        Ok(scorer)
    }
}

impl GuardRouter {
    async fn batch(&self, texts: &[String]) -> Result<Vec<Vector>, SemanticError> {
        let vectors = timeout(EMBEDDING_TIMEOUT, self.embedder.embed(&self.model, texts)).await??;
        if vectors.len() != texts.len() {
            return Err(SemanticError::Count {
                expected: texts.len(),
                found: vectors.len(),
            });
        }
        Ok(vectors)
    }

    // B327 returns just the winning name, but a guardrail violation also reports its top-k mean.
    fn similarity(&self, query: &[f64], name: &str) -> Result<f64, MathError> {
        let mut scores = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter().enumerate() {
            let score = cosine_similarity(query, &entry.vector, index)?;
            scores.push((entry.route.as_ref(), score));
        }
        scores.sort_by(|left, right| right.1.total_cmp(&left.1));
        scores.truncate(TOP_K);
        scores.sort_by(|left, right| left.1.total_cmp(&right.1));
        let matched: Vec<_> = scores
            .into_iter()
            .filter_map(|(route, score)| (route == name).then_some(score))
            .collect();
        Ok(mean(&matched))
    }
}

#[async_trait]
impl SemanticRouteScorer for GuardRouter {
    type Error = SemanticError;

    async fn score(&self, text: &str) -> Result<Vec<RouteChoice>, Self::Error> {
        let vectors = self.batch(&[text.to_owned()]).await?;
        let query = vectors.first().ok_or(SemanticError::Count {
            expected: 1,
            found: 0,
        })?;
        let Some(name) = select(&self.entries, query)? else {
            return Ok(Vec::new());
        };
        let score = self.similarity(query, &name)?;
        Ok(vec![RouteChoice {
            name: Some(name),
            similarity_score: Some(score),
        }])
    }
}

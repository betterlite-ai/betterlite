use std::sync::Arc;

use async_trait::async_trait;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::builder::SemanticRouterBuilder;
use betterlite_guardrails::semantic_guard::semantic_guard_route_loading::route::Route;
use betterlite_guardrails::semantic_guard_hook::init::{SemanticGuardArgs, SemanticGuardInitError};
use betterlite_guardrails::semantic_guard_hook::scoring::{RouteChoice, SemanticRouteScorer};
use betterlite_guardrails::semantic_guard_hook::{SemanticGuardrail, load_routes};
use betterlite_router::semantic_math::{MathError, cosine_similarity, mean, validate_documents};
use betterlite_router::semantic_router::index::{RouteIndex, parse_inline};
use betterlite_router::semantic_router::select::{BuiltEntry, TOP_K, select};
use betterlite_router::semantic_router::service::EMBEDDING_TIMEOUT;
use betterlite_semantic::{EmbedError, Vector};
use futures_util::future::BoxFuture;
use serde::Serialize;
use tokio::sync::OnceCell;
use tokio::time::timeout;

use super::error::SemanticError;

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
        let index = route_index(routes, global_threshold)?;
        self.encode(&index).await
    }
}

fn route_index(routes: Vec<Route>, global_threshold: f64) -> Result<RouteIndex, SemanticError> {
    // Route::from_definition already applied the global fallback to every unset threshold.
    if !global_threshold.is_finite()
        || routes
            .iter()
            .any(|route| !route.score_threshold.is_finite())
    {
        return Err(SemanticError::Threshold);
    }
    Ok(parse_inline(&serde_json::to_string(&RouteConfig {
        routes,
    })?)?)
}

pub struct LazyRouter {
    slot: Arc<EmbedderSlot>,
    model: String,
    index: RouteIndex,
    scorer: OnceCell<GuardRouter>,
}

impl LazyRouter {
    pub(super) fn load(
        args: &SemanticGuardArgs,
        base: GuardrailBase,
        slot: Arc<EmbedderSlot>,
    ) -> Result<SemanticGuardrail<Self>, ClassBuildError> {
        let routes = load_routes(args)?;
        if routes.is_empty() {
            return Err(ClassBuildError::NoRoutes);
        }
        let route_count = routes.len();
        let index = route_index(routes, args.similarity_threshold).map_err(|error| {
            tracing::error!(%error, "cannot build semantic route index");
            ClassBuildError::InvalidIndex
        })?;
        let deferred = Self {
            slot,
            model: args.embedding_model.clone(),
            index,
            scorer: OnceCell::new(),
        };
        Ok(SemanticGuardrail {
            base,
            router: deferred,
            embedding_model: args.embedding_model.clone(),
            similarity_threshold: args.similarity_threshold,
            on_flagged_action: args.on_flagged_action.clone(),
            route_count,
        })
    }

    pub(super) async fn embedded(&self) -> Result<&GuardRouter, SemanticError> {
        let builder = RouterSemanticBuilder {
            slot: &self.slot,
            embedding_model: &self.model,
        };
        self.scorer
            .get_or_try_init(|| builder.encode(&self.index))
            .await
    }
}

#[async_trait]
impl SemanticRouteScorer for LazyRouter {
    type Error = SemanticError;

    async fn score(&self, text: &str) -> Result<Vec<RouteChoice>, Self::Error> {
        self.embedded().await?.score(text).await
    }
}

impl RouterSemanticBuilder<'_> {
    async fn encode(&self, index: &RouteIndex) -> Result<GuardRouter, SemanticError> {
        let embedder = self
            .slot
            .get()
            .ok_or(SemanticGuardInitError::MissingRouter)?;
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
            for (row, vector) in index.rows.iter().zip(vectors) {
                scorer.entries.push(BuiltEntry {
                    route: Arc::clone(&row.route),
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

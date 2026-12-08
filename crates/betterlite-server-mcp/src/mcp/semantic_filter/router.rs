use betterlite_router::semantic_math::{MathError, cosine_similarity, mean, validate_documents};

use super::error::SemanticFilterError;

// a tool route exactly as semantic-router stores it: one embedding per description and its score threshold
#[derive(Debug)]
pub(super) struct RouteVector {
    pub(super) name: String,
    pub(super) vector: Vec<f64>,
    pub(super) score_threshold: f64,
}

#[derive(Debug)]
pub(super) struct ToolRouter {
    pub(super) top_k: usize,
    pub(super) routes: Vec<RouteVector>,
}

struct ScoredRoute<'route> {
    name: &'route str,
    score: f64,
    index: usize,
}

impl ToolRouter {
    pub(super) fn new(
        names: &[String],
        vectors: Vec<Vec<f64>>,
        top_k: usize,
        score_threshold: f64,
    ) -> Result<Self, SemanticFilterError> {
        if top_k < 1 {
            return Err(SemanticFilterError::TopK { top_k });
        }
        if names.len() != vectors.len() {
            return Err(SemanticFilterError::VectorCount {
                expected: names.len(),
                returned: vectors.len(),
            });
        }
        validate_documents(&vectors)?;
        let routes = names
            .iter()
            .cloned()
            .zip(vectors)
            .map(|(name, vector)| RouteVector {
                name,
                vector,
                score_threshold,
            })
            .collect();
        Ok(Self { top_k, routes })
    }

    pub(super) fn add(
        &mut self,
        names: &[String],
        vectors: Vec<Vec<f64>>,
        score_threshold: f64,
    ) -> Result<(), SemanticFilterError> {
        if names.len() != vectors.len() {
            return Err(SemanticFilterError::VectorCount {
                expected: names.len(),
                returned: vectors.len(),
            });
        }
        validate_documents(&vectors)?;
        if let Some(first) = self.routes.first() {
            check_width(first.vector.len(), &vectors)?;
        }
        for (name, vector) in names.iter().zip(vectors) {
            self.routes.push(RouteVector {
                name: name.clone(),
                vector,
                score_threshold,
            });
        }
        Ok(())
    }

    pub(super) fn select(
        &self,
        query: &[f64],
        available_names: &[String],
        limit: usize,
    ) -> Result<Vec<String>, MathError> {
        let scored = self.scored_rows(query, available_names)?;
        let route_scores = group_route_scores(&scored);
        Ok(self.passed_names(route_scores, limit))
    }

    fn scored_rows<'route>(
        &'route self,
        query: &[f64],
        available_names: &[String],
    ) -> Result<Vec<ScoredRoute<'route>>, MathError> {
        let mut scored = Vec::new();
        for (index, route) in self.routes.iter().enumerate() {
            if !available_names.contains(&route.name) {
                continue;
            }
            let score = cosine_similarity(query, &route.vector, index)?;
            scored.push(ScoredRoute {
                name: &route.name,
                score,
                index,
            });
        }
        // the highest top_k rows, the earlier row winning a tie, read back in ascending score order
        scored.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.index.cmp(&right.index))
        });
        scored.truncate(self.top_k.min(scored.len()));
        scored.sort_by(|left, right| {
            left.score
                .total_cmp(&right.score)
                .then_with(|| left.index.cmp(&right.index))
        });
        Ok(scored)
    }

    fn passed_names(&self, route_scores: Vec<(&str, f64)>, limit: usize) -> Vec<String> {
        let mut matched = Vec::new();
        for (name, score) in route_scores {
            let threshold = self
                .routes
                .iter()
                .find(|route| route.name == name)
                .map_or(0.0_f64, |route| route.score_threshold);
            // the source reads a zero threshold as falsy and always passes it; any other threshold compares as usual
            if threshold != 0.0_f64 && score < threshold {
                continue;
            }
            matched.push(name.to_owned());
            if matched.len() >= limit {
                break;
            }
        }
        matched
    }
}

fn group_route_scores<'route>(ranked: &[ScoredRoute<'route>]) -> Vec<(&'route str, f64)> {
    let mut groups: Vec<(&str, Vec<f64>)> = Vec::new();
    for row in ranked {
        match groups.iter_mut().find(|(name, _)| *name == row.name) {
            Some((_, entries)) => entries.push(row.score),
            None => groups.push((row.name, vec![row.score])),
        }
    }
    let mut route_scores: Vec<(&str, f64)> = groups
        .iter()
        .map(|(name, entries)| (*name, mean(entries)))
        .collect();
    // a stable descending sort keeps the first-appearance order of equal means
    route_scores.sort_by(|left, right| right.1.total_cmp(&left.1));
    route_scores
}

fn check_width(expected: usize, vectors: &[Vec<f64>]) -> Result<(), MathError> {
    for (index, vector) in vectors.iter().enumerate() {
        if vector.len() != expected {
            return Err(MathError::Dimension {
                index,
                expected,
                found: vector.len(),
            });
        }
    }
    Ok(())
}

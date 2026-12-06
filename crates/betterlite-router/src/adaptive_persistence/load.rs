use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::adaptive_classification::config::{AdaptiveRouterConfig, AdaptiveRouterPreferences};
use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_selection::costs::normalized_cost;
use crate::adaptive_selection::{REQUEST_TYPES, SnapshotCell, default_preferences};
use crate::bandit_math::error::BanditMathError;
use crate::bandit_math::{BanditCell, Candidate, initial_cell, pick_best};
use crate::learning_math::accumulate;

use super::error::AdaptivePersistenceError;
use super::service::{AdaptivePersistence, Cells};
use super::store::{AdaptiveStore, StateRow};

// load_state_from_db's result: the rows it applied, and whether the load stopped early
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadReport {
    pub loaded: usize,
    pub failed: bool,
}

// _init_cold_start_cells: one prior per request type and model, in declaration and model_list order
pub(super) fn cold_cells(
    config: &AdaptiveRouterConfig,
    preferences: &IndexMap<String, AdaptiveRouterPreferences>,
) -> Result<Cells, BanditMathError> {
    let mut cells = IndexMap::new();
    for request_type in REQUEST_TYPES {
        for model in &config.available_models {
            let preferences = preferences
                .get(model)
                .cloned()
                .unwrap_or_else(default_preferences);
            let cell = initial_cell(&preferences, request_type)?;
            cells.insert((request_type, model.clone()), cell);
        }
    }
    Ok(cells)
}

impl<S> AdaptivePersistence<S>
where
    S: AdaptiveStore,
{
    // load_state_from_db: a stored row is a delta, not a posterior, so it adds to a fresh cold prior
    pub async fn load_state_from_db(&self) -> LoadReport {
        // _state_loaded is set whether or not the load worked, so a database blip is not retried
        self.loaded.store(true, Ordering::SeqCst);
        let rows = match self.store.find_state_rows(&self.router_name).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(
                    router = %self.router_name,
                    %error,
                    "failed to load the adaptive state from DB"
                );
                return LoadReport {
                    loaded: 0,
                    failed: true,
                };
            }
        };
        let (cells, loaded) = self.cells_from_rows(&rows);
        *self.cells.write().unwrap_or_else(PoisonError::into_inner) = cells;
        LoadReport {
            loaded,
            failed: false,
        }
    }

    fn cells_from_rows(&self, rows: &[StateRow]) -> (Cells, usize) {
        let mut cells = self.cold.clone();
        let mut loaded = 0_usize;
        for row in rows {
            if let Some((key, cell)) = self.applied_row(row) {
                cells.insert(key, cell);
                loaded = loaded.saturating_add(1);
            }
        }
        (cells, loaded)
    }

    // an unknown request type or model is skipped, and a row that is not finite keeps its cold prior
    fn applied_row(&self, row: &StateRow) -> Option<((RequestType, String), BanditCell)> {
        let request_type = row.request_type.parse::<RequestType>().ok()?;
        if !self.config.available_models.contains(&row.model_name) {
            return None;
        }
        let key = (request_type, row.model_name.clone());
        let prior = self.cold.get(&key).copied()?;
        match accumulate(prior, row.alpha, row.beta) {
            Ok(cell) => Some((key, cell)),
            Err(error) => {
                tracing::warn!(
                    router = %self.router_name,
                    model = %row.model_name,
                    %error,
                    "the persisted adaptive state row is not finite; its cell keeps the cold-start prior"
                );
                None
            }
        }
    }

    // get_state_snapshot's cells: sorted by (request_type text, model), the way LiteLLM sorts them
    #[must_use]
    pub fn cells_snapshot(&self) -> Vec<SnapshotCell> {
        let cells = self.cells.read().unwrap_or_else(PoisonError::into_inner);
        let mut snapshot = Vec::with_capacity(cells.len());
        for ((request_type, model), cell) in cells.iter() {
            snapshot.push(SnapshotCell {
                request_type: *request_type,
                model: model.clone(),
                alpha: cell.alpha,
                beta: cell.beta,
                samples: cell.total_samples(),
                quality_mean: cell.quality_mean(),
            });
        }
        drop(cells);
        snapshot.sort_by_cached_key(|cell| (cell.request_type.to_string(), cell.model.clone()));
        snapshot
    }

    // pick_model over the loaded posterior: one Thompson draw per model, scored as B339 scores it
    pub fn pick_model(
        &self,
        request_type: RequestType,
    ) -> Result<String, AdaptivePersistenceError> {
        let cells = self.cells.read().unwrap_or_else(PoisonError::into_inner);
        let mut all_costs = Vec::with_capacity(self.config.available_models.len());
        for model in &self.config.available_models {
            all_costs.push(self.costs.get(model).copied().unwrap_or(Decimal::ZERO));
        }
        let mut candidates = Vec::with_capacity(self.config.available_models.len());
        for model in &self.config.available_models {
            let cell = cells
                .get(&(request_type, model.clone()))
                .copied()
                .ok_or_else(|| AdaptivePersistenceError::MissingCell {
                    router_name: self.router_name.clone(),
                    request_type,
                    model: model.clone(),
                })?;
            let economy_score = normalized_cost(
                self.costs.get(model).copied().unwrap_or(Decimal::ZERO),
                &all_costs,
            )?;
            candidates.push(Candidate {
                model: model.as_str(),
                cell,
                economy_score,
            });
        }
        drop(cells);
        let mut sampler = self.sampler.lock().unwrap_or_else(PoisonError::into_inner);
        pick_best(&candidates, self.config.weights, &mut sampler)
            .map_err(AdaptivePersistenceError::from)
    }
}

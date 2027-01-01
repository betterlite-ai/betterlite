use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::adaptive_classification::config::{AdaptiveRouterConfig, AdaptiveRouterPreferences};
use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_selection::costs::normalized_cost;
use crate::adaptive_selection::snapshot::snapshot_cells;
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
            let resolved = preferences
                .get(model)
                .cloned()
                .unwrap_or_else(default_preferences);
            let cell = initial_cell(&resolved, request_type)?;
            cells.insert((request_type, model.clone()), cell);
        }
    }
    Ok(cells)
}

// load_state_from_db: a stored row is a delta, not a posterior, so it adds to a fresh cold prior
pub async fn load_state_from_db<S>(service: &AdaptivePersistence<S>) -> LoadReport
where
    S: AdaptiveStore,
{
    let Some((applied, loaded)) = read_cells(service).await else {
        return LoadReport {
            loaded: 0,
            failed: true,
        };
    };
    replace_cells(service, applied);
    LoadReport {
        loaded,
        failed: false,
    }
}

// A live router must merge only the persisted cells, since it can learn during the read.
pub async fn load_applied_cells<S>(service: &AdaptivePersistence<S>) -> Vec<SnapshotCell>
where
    S: AdaptiveStore,
{
    read_cells(service)
        .await
        .map_or_else(Vec::new, |(applied, _)| {
            let snapshot = snapshot_from_map(&applied);
            replace_cells(service, applied);
            snapshot
        })
}

async fn read_cells<S>(service: &AdaptivePersistence<S>) -> Option<(Cells, usize)>
where
    S: AdaptiveStore,
{
    // _state_loaded is set whether or not the load worked, so a database blip is not retried.
    service.loaded.store(true, Ordering::SeqCst);
    match service.store.find_state_rows(&service.router_name).await {
        Ok(rows) => Some(cells_from_rows(service, &rows)),
        Err(error) => {
            tracing::warn!(
                router = %service.router_name,
                %error,
                "failed to load the adaptive state from DB"
            );
            None
        }
    }
}

fn replace_cells<S>(service: &AdaptivePersistence<S>, applied: Cells) {
    let mut cells = service.cold.clone();
    cells.extend(applied);
    *service
        .cells
        .write()
        .unwrap_or_else(PoisonError::into_inner) = cells;
}

fn cells_from_rows<S>(service: &AdaptivePersistence<S>, rows: &[StateRow]) -> (Cells, usize)
where
    S: AdaptiveStore,
{
    let mut cells = Cells::new();
    let mut loaded = 0_usize;
    for row in rows {
        if let Some((key, cell)) = applied_row(service, row) {
            cells.insert(key, cell);
            loaded = loaded.saturating_add(1);
        }
    }
    (cells, loaded)
}

// an unknown request type or model is skipped, and a row that is not finite keeps its cold prior
fn applied_row<S>(
    service: &AdaptivePersistence<S>,
    row: &StateRow,
) -> Option<((RequestType, String), BanditCell)>
where
    S: AdaptiveStore,
{
    let request_type = row.request_type.parse::<RequestType>().ok()?;
    if !service.config.available_models.contains(&row.model_name) {
        return None;
    }
    let key = (request_type, row.model_name.clone());
    let prior = service.cold.get(&key).copied()?;
    match accumulate(prior, row.alpha, row.beta) {
        Ok(cell) => Some((key, cell)),
        Err(error) => {
            tracing::warn!(
                router = %service.router_name,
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
pub fn cells_snapshot<S>(service: &AdaptivePersistence<S>) -> Vec<SnapshotCell>
where
    S: AdaptiveStore,
{
    let cells = service.cells.read().unwrap_or_else(PoisonError::into_inner);
    let snapshot = snapshot_from_map(&cells);
    drop(cells);
    snapshot
}

fn snapshot_from_map(cells: &Cells) -> Vec<SnapshotCell> {
    snapshot_cells(
        cells
            .iter()
            .map(|((request_type, model), cell)| (*request_type, model.as_str(), cell)),
    )
}

// pick_model over the loaded posterior: one Thompson draw per model, scored as B339 scores it
pub fn pick_model<S>(
    service: &AdaptivePersistence<S>,
    request_type: RequestType,
) -> Result<String, AdaptivePersistenceError>
where
    S: AdaptiveStore,
{
    let cells = service.cells.read().unwrap_or_else(PoisonError::into_inner);
    let mut all_costs = Vec::with_capacity(service.config.available_models.len());
    for model in &service.config.available_models {
        all_costs.push(service.costs.get(model).copied().unwrap_or(Decimal::ZERO));
    }
    let mut candidates = Vec::with_capacity(service.config.available_models.len());
    for model in &service.config.available_models {
        let cell = cells
            .get(&(request_type, model.clone()))
            .copied()
            .ok_or_else(|| AdaptivePersistenceError::MissingCell {
                router_name: service.router_name.clone(),
                request_type,
                model: model.clone(),
            })?;
        let economy_score = normalized_cost(
            service.costs.get(model).copied().unwrap_or(Decimal::ZERO),
            &all_costs,
        )?;
        candidates.push(Candidate {
            model: model.as_str(),
            cell,
            economy_score,
        });
    }
    drop(cells);
    let mut sampler = service
        .sampler
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    pick_best(&candidates, service.config.weights, &mut sampler)
        .map_err(AdaptivePersistenceError::from)
}

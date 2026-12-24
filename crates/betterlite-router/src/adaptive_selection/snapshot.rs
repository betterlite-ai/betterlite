use indexmap::IndexMap;

use super::SnapshotCell;
use crate::adaptive_classification::request_type::RequestType;
use crate::bandit_math::BanditCell;

// one router's posterior: a cell per request type and available model
pub type TypedCells = IndexMap<RequestType, IndexMap<String, BanditCell>>;

// get_state_snapshot's cells: sorted by (request_type text, model), the way LiteLLM sorts them
pub fn snapshot_cells<'cells, Cells>(cells: Cells) -> Vec<SnapshotCell>
where
    Cells: IntoIterator<Item = (RequestType, &'cells str, &'cells BanditCell)>,
{
    let mut snapshot: Vec<SnapshotCell> = cells
        .into_iter()
        .map(|(request_type, model, cell)| SnapshotCell {
            request_type,
            model: model.to_owned(),
            alpha: cell.alpha,
            beta: cell.beta,
            samples: cell.total_samples(),
            quality_mean: cell.quality_mean(),
        })
        .collect();
    snapshot.sort_by_cached_key(|cell| (cell.request_type.to_string(), cell.model.clone()));
    snapshot
}

// AdaptiveRouter.get_state_snapshot's cells, for the standalone router and the complexity placement alike
#[must_use]
pub fn typed_snapshot(cells: &TypedCells) -> Vec<SnapshotCell> {
    snapshot_cells(cells.iter().flat_map(|(request_type, per_model)| {
        per_model
            .iter()
            .map(|(model, cell)| (*request_type, model.as_str(), cell))
    }))
}

// a loaded cell replaces the router's prior for its pair; a pair the router does not hold is skipped
pub fn adopt_cell(cells: &mut TypedCells, loaded: &SnapshotCell) {
    if let Some(held) = cells
        .get_mut(&loaded.request_type)
        .and_then(|per_model| per_model.get_mut(&loaded.model))
    {
        *held = BanditCell {
            alpha: loaded.alpha,
            beta: loaded.beta,
        };
    }
}

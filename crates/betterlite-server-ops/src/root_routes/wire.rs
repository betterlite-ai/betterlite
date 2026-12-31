use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_selection::{SnapshotCell, StateSnapshot};

use super::RouterLive;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(super) struct RoutersBody {
    pub(super) routers: Vec<SnapshotWire>,
}

// get_state_snapshot's one flat object: the bandit fields, then the post-call counters and the queue
#[derive(Debug, Serialize)]
pub(super) struct SnapshotWire {
    #[serde(flatten)]
    pub(super) bandit: BanditWire,
    #[serde(flatten)]
    pub(super) live: LiveWire,
}

#[derive(Debug, Serialize)]
pub(super) struct BanditWire {
    router_name: String,
    available_models: Vec<String>,
    weights: WeightsWire,
    model_costs: IndexMap<String, CostWire>,
    cells: Vec<CellWire>,
}

#[derive(Debug, Serialize)]
struct WeightsWire {
    quality: f64,
    // LiteLLM's cost weight is a dimensionless score weight, not a price
    #[serde(rename = "cost")]
    economy: f64,
}

// the exact Decimal value lands as a JSON number, as LiteLLM's float costs do
#[derive(Debug, Serialize)]
struct CostWire(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal);

#[derive(Debug, Serialize)]
pub(super) struct LiveWire {
    feedback_contexts_live: usize,
    feedback_attributed_total: u64,
    feedback_without_context_total: u64,
    cross_model_feedback_total: u64,
    response_signal_updates_total: u64,
    queue: QueueWire,
}

#[derive(Debug, Serialize)]
struct QueueWire {
    state_pending: usize,
    session_pending: usize,
    max_state_seen: usize,
    max_session_seen: usize,
}

#[derive(Debug, Serialize)]
struct CellWire {
    request_type: RequestType,
    model: String,
    alpha: f64,
    beta: f64,
    samples: u64,
    quality_mean: f64,
}

impl From<StateSnapshot> for BanditWire {
    fn from(snapshot: StateSnapshot) -> Self {
        let StateSnapshot {
            router_name,
            available_models,
            weights,
            model_costs,
            cells,
        } = snapshot;
        Self {
            router_name,
            available_models,
            weights: WeightsWire {
                quality: weights.quality,
                economy: weights.economy,
            },
            model_costs: model_costs
                .into_iter()
                .map(|(model, amount)| (model, CostWire(amount)))
                .collect(),
            cells: cells.into_iter().map(CellWire::from).collect(),
        }
    }
}

impl From<SnapshotCell> for CellWire {
    fn from(cell: SnapshotCell) -> Self {
        Self {
            request_type: cell.request_type,
            model: cell.model,
            alpha: cell.alpha,
            beta: cell.beta,
            samples: cell.samples,
            quality_mean: cell.quality_mean,
        }
    }
}

impl From<RouterLive> for LiveWire {
    fn from(live: RouterLive) -> Self {
        let RouterLive {
            feedback,
            feedback_contexts_live,
            queue,
        } = live;
        Self {
            feedback_contexts_live,
            feedback_attributed_total: feedback.attributed,
            feedback_without_context_total: feedback.without_context,
            cross_model_feedback_total: feedback.cross_model,
            response_signal_updates_total: feedback.response_updates,
            queue: QueueWire {
                state_pending: queue.state_pending,
                session_pending: queue.session_pending,
                max_state_seen: queue.max_state_seen,
                max_session_seen: queue.max_session_seen,
            },
        }
    }
}

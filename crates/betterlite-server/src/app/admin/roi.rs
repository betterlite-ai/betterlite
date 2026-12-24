#![allow(
    clippy::disallowed_types,
    reason = "the ROI slot stays empty until mount_roi builds the routes' state, after the lifespan registered the job that reads it"
)]

use std::sync::{Arc, OnceLock};

use crate::roi_routes::state::RoiRouteState;

// Started, StartupOutputs and Shared carry the one slot, so the refresh job and the routes share one state
pub type RoiSlot = OnceLock<Arc<RoiRouteState>>;

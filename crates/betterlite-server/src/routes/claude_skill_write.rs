use std::sync::Arc;

use axum::{Extension, Router};
use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::claude_skill_write::mount;
use crate::api::claude_skill_write::search::SkillSearch;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let writes = mount(state, ApiLimits::default());
    let search = Arc::new(SkillSearch::new(state));
    writes.layer(Extension(search))
}

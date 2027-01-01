use std::sync::Arc;

use axum::Router;
use betterlite_core::api::api_boundaries::ApiLimits;

use crate::api::claude_skill_read::mount;
use crate::api::claude_skill_write::search::SkillSearch;
use crate::app::inference::skill_calls::pipeline::SkillProcessor;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    mount(
        state,
        ApiLimits::default(),
        SkillProcessor::new(state),
        SkillSearch::new(state),
    )
}

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::world::{Stage, World, lock};
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::team_delete::error::TeamDeleteError;
use crate::team_delete::ports::TeamModelDeletion;

pub struct FakeModels {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl TeamModelDeletion for FakeModels {
    async fn delete_team_models(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.record_joined("models", team_ids);
        if !state.should_fail(Stage::Models) {
            return Ok(());
        }
        drop(state);
        Err(TeamDeleteError::Models(
            ModelTeamAssignmentError::NoDatabase,
        ))
    }
}

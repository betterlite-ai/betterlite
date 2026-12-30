use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamQueryError, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

#[async_trait]
pub trait TeamRows: Send + Sync {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError>;
}

// _repo_team_table pins the read to the writer while it is up, so a team created a moment ago is already there; a writer outage reads the routed target
pub struct WriterTeamRows {
    pub stores: RoutedStores,
}

#[async_trait]
impl TeamRows for WriterTeamRows {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        let repository = TeamRepository {
            database: TeamDatabase {
                db: self.stores.read_target(),
                writer_db: &self.stores.writer,
            },
            use_writer: !self
                .stores
                .availability
                .writer_unavailable
                .load(Ordering::SeqCst),
        };
        repository.find_by_id(team_id).await
    }
}

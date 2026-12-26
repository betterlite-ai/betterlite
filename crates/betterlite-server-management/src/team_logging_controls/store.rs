use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::table_ops::columns::TeamColumn;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamQueryError, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use chrono::Utc;

use crate::team_callback_policy::error::HttpFailure;
use crate::team_limits::write::{TeamWriteError, write_team_update};

#[derive(Debug, thiserror::Error)]
pub enum TeamLoggingStoreError {
    #[error(transparent)]
    Read(#[from] TeamQueryError),
    #[error(transparent)]
    Write(#[from] TeamWriteError),
    // an injected store's failure that is neither an HTTPException nor a ProxyException
    #[error("{message}")]
    Failed { message: String },
    // an HTTPException raised before the endpoint's try block could convert it
    #[error("the team store raised an HTTPException")]
    RaisedHttp(HttpFailure),
    #[error("the team store raised {}", .0.message)]
    Raised(Box<ProxyException>),
}

// the two team-table operations these endpoints perform; the endpoints' except blocks see what a store raises
#[async_trait]
pub trait TeamLoggingStore: Send + Sync {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError>;

    async fn update_metadata(
        &self,
        team_id: &str,
        metadata: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError>;
}

pub struct PostgresTeamLoggingStore {
    pub stores: RoutedStores,
}

#[async_trait]
impl TeamLoggingStore for PostgresTeamLoggingStore {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError> {
        let repository = TeamRepository {
            database: TeamDatabase {
                db: self.stores.read_target(),
                writer_db: &self.stores.writer,
            },
            use_writer: false,
        };
        repository
            .find_by_id(team_id)
            .await
            .map_err(TeamLoggingStoreError::Read)
    }

    // Prisma writes metadata as json.dumps(metadata) into a JSONB column, so the stored value is a JSON string
    async fn update_metadata(
        &self,
        team_id: &str,
        metadata: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError> {
        let mut data = BTreeMap::new();
        data.insert(
            TeamColumn::Metadata,
            TokenValue::Json(JsonData::String(metadata.to_owned())),
        );
        let updated =
            write_team_update(&self.stores.writer, team_id, &data, None, Utc::now()).await?;
        Ok(updated)
    }
}

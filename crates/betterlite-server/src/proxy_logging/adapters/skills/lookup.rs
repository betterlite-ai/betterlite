use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::skills::wiring::lookup::{SkillLookup, SkillRow};
use betterlite_core::skills::store::{HostedSkillStore, SkillIdSource};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use thiserror::Error;
use tokio::time::error::Elapsed;
use tokio::time::timeout;
use uuid::Uuid;

use super::repository::{OwnedSkillRepository, SKILL_LOOKUP_TIMEOUT};
use crate::server::chat_setup::vertex_embedding::media_clock;

#[derive(Debug, Error)]
#[error("the skill lookup for {skill_id} did not answer within {deadline:?}")]
pub(super) struct SkillLookupTimeout {
    pub(super) skill_id: String,
    pub(super) deadline: Duration,
    #[source]
    pub(super) elapsed: Elapsed,
}

pub struct SkillsLookup {
    pub(super) store: Option<HostedSkillStore<OwnedSkillRepository>>,
    pub(super) lookup_timeout: Duration,
}

impl SkillsLookup {
    #[must_use]
    pub fn new(database: Option<Arc<PostgresStore>>) -> Self {
        let repository = OwnedSkillRepository {
            database,
            replica_availability: Availability::default(),
            lookup_timeout: SKILL_LOOKUP_TIMEOUT,
        };
        let ids: SkillIdSource = Arc::new(|| Uuid::new_v4().to_string());
        let store = HostedSkillStore::new(repository, ids, media_clock())
            .inspect_err(|error| {
                tracing::error!(%error, "the skills store could not be built");
            })
            .ok();
        Self {
            store,
            lookup_timeout: SKILL_LOOKUP_TIMEOUT,
        }
    }

    pub(super) async fn lookup(
        &self,
        store: &HostedSkillStore<OwnedSkillRepository>,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> Result<Option<SkillRow>, SkillLookupTimeout> {
        match timeout(self.lookup_timeout, store.fetch_skill(skill_id, principal)).await {
            Ok(Ok(row)) => Ok(row),
            Ok(Err(never)) => match never {},
            Err(elapsed) => Err(SkillLookupTimeout {
                skill_id: skill_id.to_owned(),
                deadline: self.lookup_timeout,
                elapsed,
            }),
        }
    }
}

impl SkillLookup for SkillsLookup {
    type Error = Infallible;

    async fn fetch_skill(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> Result<Option<SkillRow>, Infallible> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        match self.lookup(store, skill_id, principal).await {
            Ok(row) => Ok(row),
            Err(error) => {
                tracing::warn!(
                    skill_id = %skill_id,
                    error = %error,
                    "LiteLLMSkillsHandler: Error fetching skill"
                );
                Ok(None)
            }
        }
    }
}

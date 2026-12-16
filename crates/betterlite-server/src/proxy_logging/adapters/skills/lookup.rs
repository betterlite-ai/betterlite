use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::skills::wiring::lookup::{SkillLookup, SkillRow};
use betterlite_core::skills::store::{HostedSkillStore, SkillIdSource};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use uuid::Uuid;

use super::repository::{OwnedSkillRepository, SKILL_LOOKUP_TIMEOUT};
use crate::server::chat_setup::vertex_embedding::media_clock;

pub struct SkillsLookup {
    pub(super) store: Option<HostedSkillStore<OwnedSkillRepository>>,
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
        Self { store }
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
        store.fetch_skill(skill_id, principal).await
    }
}

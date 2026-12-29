use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::model_listing::access::{
    AccessLookups, NotAMember, TeamListing, TeamMissing,
};
use tokio::sync::OnceCell;

mod tests;

// Each listing has one caller, one effective team and at most one agent. Freeze only the grants it reads.
pub(crate) struct Snapshot<Source> {
    source: Source,
    team: OnceCell<Result<Option<TeamListing>, TeamMissing>>,
    membership: OnceCell<()>,
    team_models: OnceCell<Vec<String>>,
    key_models: OnceCell<Vec<String>>,
    ceiling: OnceCell<Option<BTreeSet<String>>>,
}

impl<Source> From<Source> for Snapshot<Source> {
    fn from(source: Source) -> Self {
        Self {
            source,
            team: OnceCell::new(),
            membership: OnceCell::new(),
            team_models: OnceCell::new(),
            key_models: OnceCell::new(),
            ceiling: OnceCell::new(),
        }
    }
}

#[async_trait]
impl<Source: AccessLookups> AccessLookups for Snapshot<Source> {
    async fn team(&self, team_id: &str) -> Result<Option<TeamListing>, TeamMissing> {
        // A missing team can be ignored for access groups, so remember that failure too.
        self.team
            .get_or_init(|| self.source.team(team_id))
            .await
            .as_ref()
            .cloned()
            .map_err(|missing| TeamMissing {
                team_id: missing.team_id.clone(),
            })
    }

    async fn validate_membership(
        &self,
        key: &UserAPIKeyAuth,
        team: &TeamListing,
    ) -> Result<(), NotAMember> {
        self.membership
            .get_or_try_init(|| self.source.validate_membership(key, team))
            .await?;
        Ok(())
    }

    async fn team_access_group_models(&self, team: Option<&TeamListing>) -> Vec<String> {
        self.team_models
            .get_or_init(|| self.source.team_access_group_models(team))
            .await
            .clone()
    }

    async fn key_access_group_models(
        &self,
        key: &UserAPIKeyAuth,
        team: Option<&TeamListing>,
    ) -> Vec<String> {
        self.key_models
            .get_or_init(|| self.source.key_access_group_models(key, team))
            .await
            .clone()
    }

    async fn agent_ceiling(&self, agent_id: &str) -> Option<BTreeSet<String>> {
        self.ceiling
            .get_or_init(|| self.source.agent_ceiling(agent_id))
            .await
            .clone()
    }
}

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use super::error::TeamDeleteError;
use crate::key_archive::clock::ArchiveClock;

// the statements delete_team issues, split at the same seams so a test can fail one stage at a time
#[async_trait]
pub trait TeamDeleteTables: Send + Sync {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError>;

    async fn find_team_for_audit(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamQueryError>;

    async fn archive_teams(&self, records: &[JsonValue]) -> Result<(), TeamDeleteError>;

    async fn team_keys(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamDeleteError>;

    async fn archive_keys(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
        litellm_changed_by: Option<&str>,
        clock: &dyn ArchiveClock,
    ) -> Result<(), TeamDeleteError>;

    async fn delete_team_keys(&self, team_ids: &[String]) -> Result<(), TeamDeleteError>;

    async fn strip_user_reference(&self, team_id: &str) -> Result<(), TeamDeleteError>;

    async fn delete_memberships(&self, team_ids: &[String]) -> Result<(), TeamDeleteError>;

    async fn users_by_emails(
        &self,
        emails: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, TeamDeleteError>;

    async fn delete_teams_and_resweep(&self, team_ids: &[String]) -> Result<(), TeamDeleteError>;

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), TeamDeleteError>;
}

// B836's delete_team_models behind a port, so the endpoint can stop before or after the model rows
#[async_trait]
pub trait TeamModelDeletion: Send + Sync {
    async fn delete_team_models(&self, team_ids: &[String]) -> Result<(), TeamDeleteError>;
}

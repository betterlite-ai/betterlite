use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use super::rows::record_team_ids;
use super::world::{Stage, World, lock};
use crate::access_group_sync::team::TeamSyncError;
use crate::bulk_team_removal::removal::writes::key_tokens;
use crate::key_archive::KeyArchiveError;
use crate::key_archive::clock::ArchiveClock;
use crate::team_delete::error::TeamDeleteError;
use crate::team_delete::ports::TeamDeleteTables;

type TeamLookup = Result<Option<LiteLLMTeamTable>, TeamQueryError>;
type TeamKeys = Result<Vec<LiteLLMVerificationToken>, TeamDeleteError>;

// each delete stage records its event and then fails when the scenario asks for it
fn record_and_fail(
    state: &mut World,
    event: &str,
    failure_stage: Stage,
    team_ids: &[String],
) -> Result<(), TeamDeleteError> {
    state.record_joined(event, team_ids);
    state.fail_database(failure_stage)
}

pub struct FakeTables {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl TeamDeleteTables for FakeTables {
    async fn find_team(&self, team_id: &str) -> TeamLookup {
        let mut state = lock(&self.state);
        state.events.push(format!("read:{team_id}"));
        state.fail_query(Stage::Read)?;
        Ok(state.teams.get(team_id).cloned())
    }

    async fn find_team_for_audit(&self, team_id: &str) -> TeamLookup {
        let mut state = lock(&self.state);
        state.events.push(format!("audit_read:{team_id}"));
        state.fail_query(Stage::AuditRead)?;
        Ok(state.audit_view(team_id))
    }

    async fn archive_teams(&self, records: &[JsonValue]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.record_joined("archive", &record_team_ids(records));
        state.fail_database(Stage::Archive)?;
        state.archives.extend(records.iter().cloned());
        drop(state);
        Ok(())
    }

    async fn team_keys(&self, team_ids: &[String]) -> TeamKeys {
        let mut state = lock(&self.state);
        state.record_joined("keys", team_ids);
        state.fail_database(Stage::TeamKeys)?;
        Ok(state.keys_for(team_ids))
    }

    async fn archive_keys(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        _litellm_changed_by: Option<&str>,
        _clock: &dyn ArchiveClock,
    ) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        let tokens = key_tokens(keys);
        state.record_joined("key_archive", &tokens);
        if state.should_fail(Stage::KeyArchive) {
            return Err(TeamDeleteError::KeyArchive(KeyArchiveError::Database {
                source: DbError::NoDbConnected,
            }));
        }
        state.archived_keys.extend(tokens);
        drop(state);
        Ok(())
    }

    async fn delete_team_keys(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        record_and_fail(&mut state, "key_delete", Stage::KeyDelete, team_ids)?;
        state.drop_keys(team_ids);
        drop(state);
        Ok(())
    }

    async fn strip_user_reference(&self, team_id: &str) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.events.push(format!("user_sweep:{team_id}"));
        state.fail_database(Stage::UserSweep)?;
        state.remove_team_from_users(team_id);
        drop(state);
        Ok(())
    }

    async fn delete_memberships(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        record_and_fail(
            &mut state,
            "membership_delete",
            Stage::MembershipDelete,
            team_ids,
        )?;
        state.remove_memberships(team_ids);
        drop(state);
        Ok(())
    }

    async fn users_by_emails(
        &self,
        emails: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, TeamDeleteError> {
        let mut state = lock(&self.state);
        state.record_joined("email_lookup", emails);
        if state.should_fail(Stage::EmailLookup) {
            return Err(TeamDeleteError::UserLookup(DbError::NoDbConnected));
        }
        Ok(state.users_by_email(emails))
    }

    async fn delete_teams_and_resweep(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        let mut sorted: Vec<&String> = team_ids.iter().collect();
        sorted.sort_unstable();
        for team_id in sorted {
            state.events.push(format!("final_lock:{team_id}"));
        }
        state.record_joined("final_delete", team_ids);
        for team_id in team_ids {
            state.events.push(format!("final_user_sweep:{team_id}"));
        }
        state.record_joined("final_membership_delete", team_ids);
        state.fail_database(Stage::FinalTx)?;
        state.remove_teams(team_ids);
        for team_id in team_ids {
            state.remove_team_from_users(team_id);
        }
        state.remove_memberships(team_ids);
        drop(state);
        Ok(())
    }

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.events.push(format!("sync:{team_id}"));
        let failure = state.should_fail(Stage::Sync);
        drop(state);
        if failure {
            return Err(TeamDeleteError::Sync(TeamSyncError::Database(
                DbError::NoDbConnected,
            )));
        }
        Ok(())
    }
}

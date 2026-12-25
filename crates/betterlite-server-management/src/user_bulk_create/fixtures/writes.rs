use std::collections::{BTreeMap, BTreeSet};
use std::sync::PoisonError;

use crate::user_bulk_create::ports::AuditRow;
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use crate::bulk_user_write::contracts::{TeamAssignment, TeamWrite, TeamsData, UserCreateData};
use crate::bulk_user_write::error::BulkWriteError;
use crate::bulk_user_write::ports::{
    MemberBudgetResolver, MemberSpendInvalidation, MetadataFold, MetadataLimits, NewMemberBudget,
    RosterTransaction, TeamRosterSession, UserTableActions,
};
use crate::bulk_user_write::postgres::roster::PostgresTeamRoster;
use crate::bulk_user_write::postgres::user_table::PostgresUserTable;
use crate::proxy_request_contracts::user::TeamUserRole;
use crate::user_bulk_create::audit::{AuditError, CreationAudit};

use super::types::Step;
use super::world::World;

#[async_trait]
impl UserTableActions for World {
    async fn create_many(&self, payloads: &[UserCreateData]) -> Result<(), BulkWriteError> {
        self.record("insert".to_owned(), Step::Insert, "")
            .map_err(|_injected| BulkWriteError::MissingTeamWrite {
                team_id: "insert".to_owned(),
            })?;
        if let Some(database) = &self.database {
            PostgresUserTable {
                store: PostgresStore {
                    pool: database.pool.clone(),
                },
            }
            .create_many(payloads)
            .await?;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for row in payloads {
            state.persisted.insert(row.user_id.clone(), row.clone());
        }
        drop(state);
        Ok(())
    }
    async fn create(&self, payload: &UserCreateData) -> Result<(), BulkWriteError> {
        self.record(
            format!("insert-one:{}", payload.user_id),
            Step::Insert,
            &payload.user_id,
        )
        .map_err(|_injected| BulkWriteError::MissingTeamWrite {
            team_id: "insert".to_owned(),
        })?;
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .persisted
            .insert(payload.user_id.clone(), payload.clone());
        Ok(())
    }
    async fn find_user_ids(&self, user_ids: &[String]) -> Result<BTreeSet<String>, BulkWriteError> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(state
            .persisted
            .keys()
            .filter(|id| user_ids.contains(id))
            .cloned()
            .collect())
    }
    async fn update_teams(&self, user_id: &str, teams: &TeamsData) -> Result<(), BulkWriteError> {
        self.record(
            format!("detach:{user_id}:{}", teams.teams.join(",")),
            Step::Detach,
            user_id,
        )
        .map_err(|_injected| BulkWriteError::MissingTeamWrite {
            team_id: "detach".to_owned(),
        })?;
        if let Some(database) = &self.database {
            PostgresUserTable {
                store: PostgresStore {
                    pool: database.pool.clone(),
                },
            }
            .update_teams(user_id, teams)
            .await?;
        }
        if let Some(row) = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .persisted
            .get_mut(user_id)
        {
            row.teams.clone_from(&teams.teams);
        }
        Ok(())
    }
}

#[async_trait]
impl TeamRosterSession for World {
    async fn write_team(
        &self,
        team: &LiteLLMTeamTable,
        members: &[TeamAssignment],
        budgets: &dyn MemberBudgetResolver,
    ) -> Result<TeamWrite, BulkWriteError> {
        let team_id = &team.fields.base.team_id;
        self.record(format!("roster:{team_id}"), Step::Roster, team_id)
            .map_err(|_injected| BulkWriteError::TeamNotFound {
                team_id: team_id.clone(),
            })?;
        if let Some(database) = &self.database {
            return PostgresTeamRoster {
                store: PostgresStore {
                    pool: database.pool.clone(),
                },
            }
            .write_team(team, members, budgets)
            .await;
        }
        let after = members
            .iter()
            .map(|member| Member {
                base: MemberBase {
                    user_id: Some(member.user_id.clone()),
                    user_email: member.user_email.clone(),
                },
                role: match member.role {
                    TeamUserRole::User => MemberRole::User,
                    TeamUserRole::Admin => MemberRole::Admin,
                },
            })
            .collect();
        Ok(TeamWrite {
            team_id: team_id.clone(),
            after,
            added: members
                .iter()
                .map(|member| member.user_id.clone())
                .collect(),
            failed: BTreeMap::new(),
        })
    }
}

#[async_trait]
impl MemberBudgetResolver for World {
    async fn resolve(
        &self,
        _transaction: &dyn RosterTransaction,
        _request: &NewMemberBudget<'_>,
    ) -> Result<Option<String>, BulkWriteError> {
        Ok(None)
    }
}

impl MetadataFold for World {
    fn metadata_json(
        &self,
        metadata: Option<&BTreeMap<String, JsonData>>,
        _limits: MetadataLimits<'_>,
    ) -> Result<String, BulkWriteError> {
        serde_json::to_string(&metadata).map_err(|source| BulkWriteError::Payload { source })
    }
}

#[async_trait]
impl MemberSpendInvalidation for World {
    async fn invalidate(&self, user_id: &str, team_id: &str) -> Result<(), BulkWriteError> {
        self.record(
            format!("publish:{user_id}:{team_id}"),
            Step::Publish,
            user_id,
        )
        .map_err(|_injected| BulkWriteError::TeamNotFound {
            team_id: team_id.to_owned(),
        })
    }
}

#[async_trait]
impl CreationAudit for World {
    async fn created(
        &self,
        user: &AuditRow,
        caller: &CallerIdentity,
        _admin_name: &str,
    ) -> Result<(), AuditError> {
        self.record(
            format!(
                "audit:{}:created:{}",
                user.user_id,
                caller.user_id.as_deref().unwrap_or_default()
            ),
            Step::Audit,
            &user.user_id,
        )
        .map_err(|_injected| AuditError::Refused)
    }
}

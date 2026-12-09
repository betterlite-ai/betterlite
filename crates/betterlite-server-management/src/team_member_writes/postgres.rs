use std::convert::Infallible;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_repository::repository::{TeamQueryError, TeamTable};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use tokio::time::timeout;

use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::member_row_write::ports::MemberBudgetSelection;
use crate::team_member_add_service::{TeamMemberAddDeps, add_team_members_to_team};
use crate::team_member_identity::role::update_team_member_role;
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::{
    MemberAddSession, MemberAdditionResult, MemberBudgetUpsert, MemberBudgetWrite,
    MemberUpdateOutcome, MemberUpdatePlan, MemberUpdateSession, RoleChange,
};

// Prisma hands LiteLLM an empty list for a NULL admins, members or models column, so the decoder sees one too
const PRISMA_TEAM_LISTS: [&str; 3] = ["admins", "members", "models"];

// B10141's locked addition, with the returned row decoded the way Prisma's client would hand it over.
pub struct PostgresMemberAdd<'deps> {
    pub client: PrismaClient<'deps>,
    pub settings: &'deps Settings,
    pub params: Option<&'deps DefaultUserParams>,
    pub budget: &'deps dyn MemberBudgetSelection,
    pub timeout: Duration,
}

#[async_trait]
impl MemberAddSession for PostgresMemberAdd<'_> {
    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        team: &mut LiteLLMTeamTable,
        auth: &UserAPIKeyAuth,
    ) -> Result<MemberAdditionResult, MemberWriteError> {
        let deps = TeamMemberAddDeps {
            client: self.client,
            settings: self.settings,
            params: self.params,
            budget: self.budget,
            timeout: self.timeout,
        };
        let addition =
            add_team_members_to_team(deps, request, team, auth, Some(LITELLM_PROXY_ADMIN_NAME))
                .await?;
        let mut record = addition.team;
        fill_prisma_team_lists(&mut record);
        let Some(decoded) = decode_team_record(Some(&record)).map_err(TeamQueryError::from)? else {
            return Err(MemberWriteError::Internal {
                message: String::from("the updated team row cannot be decoded"),
            });
        };
        Ok(MemberAdditionResult {
            team: decoded,
            updated_users: addition.updated_users,
            updated_team_memberships: addition.updated_team_memberships,
        })
    }
}

// /team/member_update's one transaction: the roster rewrite first, then the member budget patch.
pub struct PostgresMemberUpdate<'store> {
    pub store: &'store PostgresStore,
    pub timeout: Duration,
}

#[async_trait]
impl MemberUpdateSession for PostgresMemberUpdate<'_> {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, MemberWriteError> {
        let found = TeamTable { store: self.store }.find_unique(team_id).await?;
        let Some(mut record) = found else {
            return Ok(None);
        };
        fill_prisma_team_lists(&mut record);
        Ok(decode_team_record(Some(&record)).map_err(TeamQueryError::from)?)
    }

    async fn update(
        &self,
        plan: &MemberUpdatePlan<'_>,
        budget: &dyn MemberBudgetWrite,
    ) -> Result<MemberUpdateOutcome, MemberWriteError> {
        let mut client = self.store.session().await?;
        let transaction = client.transaction().await.map_err(backend::<Infallible>)?;
        let write = update_under_lock(&transaction, plan, budget);
        let role_change = match timeout(self.timeout, write).await {
            Ok(role_change) => role_change?,
            Err(_) => {
                return Err(MemberWriteError::Internal {
                    message: format!("member update timed out after {}s", self.timeout.as_secs()),
                });
            }
        };
        transaction.commit().await.map_err(backend::<Infallible>)?;
        Ok(MemberUpdateOutcome { role_change })
    }
}

// _update_team_member_role and _upsert_budget_and_membership share the transaction, in that order.
async fn update_under_lock(
    transaction: &DbSession<'_>,
    plan: &MemberUpdatePlan<'_>,
    budget: &dyn MemberBudgetWrite,
) -> Result<Option<RoleChange>, MemberWriteError> {
    let role_change = match &plan.role {
        Some(role) => {
            let (before_members, after_members) = update_team_member_role(
                transaction,
                plan.team_id,
                plan.user_id,
                role.clone(),
                plan.user_email,
            )
            .await?;
            Some(RoleChange {
                before_members,
                after_members,
            })
        }
        None => None,
    };
    budget
        .upsert(
            transaction,
            &MemberBudgetUpsert {
                team_id: plan.team_id,
                user_id: plan.user_id,
                existing_budget_id: plan.existing_budget_id,
                team_default_budget_id: plan.team_default_budget_id,
                provided: plan.provided,
                actor: plan.actor,
            },
        )
        .await?;
    Ok(role_change)
}

fn fill_prisma_team_lists(record: &mut TeamRecord) {
    for column in PRISMA_TEAM_LISTS {
        if matches!(record.fields.get(column), Some(JsonData::Null)) {
            record
                .fields
                .insert(String::from(column), JsonData::Array(Vec::new()));
        }
    }
}

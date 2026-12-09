pub mod error;
mod member_tables;
pub mod roster;
mod tests;

use std::convert::Infallible;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use tokio::time::timeout;

use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use crate::member_identity::process::{MemberWriteContext, process_team_members};
use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::member_row_write::ports::MemberBudgetSelection;
use crate::team_fields::tables::team_transaction;
use crate::team_member_add_service::error::MemberAddError;
use crate::team_member_add_service::member_tables::SessionMemberTables;
use crate::team_member_add_service::roster::{update_team_members_list, write_members_with_roles};

// prisma_client.tx defaults to five seconds; a timeout rolls the transaction back
pub const MEMBER_ADD_TX_TIMEOUT: Duration = Duration::from_secs(5);

// the client and the member-write settings every add runs with
#[derive(Clone, Copy)]
pub struct TeamMemberAddDeps<'deps> {
    pub client: PrismaClient<'deps>,
    pub settings: &'deps Settings,
    pub params: Option<&'deps DefaultUserParams>,
    pub budget: &'deps dyn MemberBudgetSelection,
    pub timeout: Duration,
}

// _add_team_members_to_team's tuple: the updated row, the users it wrote and their memberships.
#[derive(Debug)]
pub struct MemberAddition {
    pub team: TeamRecord,
    pub updated_users: Vec<LiteLLMUserTable>,
    pub updated_team_memberships: Vec<LiteLLMTeamMembership>,
}

// the route's request and the team row it was made for
struct AddInput<'add> {
    request: &'add TeamMemberAddRequest,
    team: &'add mut LiteLLMTeamTable,
}

// _add_team_members_to_team: lock, reread, add every member, write the roster and commit, all on one transaction.
pub async fn add_team_members_to_team(
    deps: TeamMemberAddDeps<'_>,
    request: &TeamMemberAddRequest,
    team: &mut LiteLLMTeamTable,
    caller: &UserAPIKeyAuth,
    proxy_admin_name: Option<&str>,
) -> Result<MemberAddition, MemberAddError> {
    let admin_name = proxy_admin_name.unwrap_or(LITELLM_PROXY_ADMIN_NAME);
    let mut client = deps.client.writer.session().await?;
    let transaction = client.transaction().await.map_err(backend::<Infallible>)?;
    let input = AddInput { request, team };
    let locked = add_under_lock(&transaction, deps, input, caller, admin_name);
    let addition = match timeout(deps.timeout, locked).await {
        Ok(addition) => addition?,
        Err(_) => {
            return Err(MemberAddError::Timeout {
                seconds: deps.timeout.as_secs(),
            });
        }
    };
    transaction.commit().await.map_err(backend::<Infallible>)?;
    Ok(addition)
}

// the locked body: reread the roster under the lock, write every member, merge and store the roster.
async fn add_under_lock(
    transaction: &DbSession<'_>,
    deps: TeamMemberAddDeps<'_>,
    input: AddInput<'_>,
    caller: &UserAPIKeyAuth,
    admin_name: &str,
) -> Result<MemberAddition, MemberAddError> {
    let AddInput { request, team } = input;
    let tx = team_transaction(transaction);
    tx.execute_raw(TEAM_ADVISORY_LOCK_SQL, &[&request.team_id])
        .await?;
    let Some(locked) = tx.members_with_roles(&request.team_id).await? else {
        return Err(MemberAddError::TeamDeleted {
            team_id: request.team_id.clone(),
        });
    };
    team.fields.base.members_with_roles = locked;
    let tables = SessionMemberTables {
        session: transaction,
    };
    let writes = MemberWriteContext {
        settings: deps.settings,
        params: deps.params,
        tables: &tables,
        budget: deps.budget,
    };
    let processed = process_team_members(request, team, caller, admin_name, &writes).await?;
    update_team_members_list(request, team, &processed.users);
    let roster = &team.fields.base.members_with_roles;
    let Some(written) = write_members_with_roles(transaction, &request.team_id, roster).await?
    else {
        return Err(MemberAddError::TeamDeleted {
            team_id: request.team_id.clone(),
        });
    };
    Ok(MemberAddition {
        team: written,
        updated_users: processed.users,
        updated_team_memberships: processed.memberships,
    })
}

use std::collections::BTreeMap;

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::{InternalUserDefaults, Settings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use uuid::Uuid;

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection, MemberTableWrites,
};
use crate::member_row_write::request::MemberRowWriteRequest;

// add_new_member's tuple: both rows, since a call without a returned user fails after the budget step.
#[derive(Debug)]
pub struct AddedMember {
    pub user: LiteLLMUserTable,
    pub membership: LiteLLMTeamMembership,
}

// litellm/proxy/management_helpers/utils.py add_new_member: user row, then budget, then membership.
pub async fn add_new_member(
    settings: &Settings,
    params: Option<&DefaultUserParams>,
    request: &MemberRowWriteRequest<'_>,
    tables: &dyn MemberTableWrites,
    budget: &dyn MemberBudgetSelection,
) -> Result<AddedMember, MemberRowWriteError> {
    let returned_user = member_user(settings, params, request, tables).await?;
    // the budget is resolved even when no user row came back or the member named no identity
    let budget_id = member_budget(request, tables.session(), budget).await?;
    let Some(user) = returned_user else {
        return Err(MemberRowWriteError::MissingUser);
    };
    let membership = tables
        .upsert_membership(&user.user_id, request.team_id, budget_id.as_deref())
        .await?;
    Ok(AddedMember { user, membership })
}

async fn member_user(
    settings: &Settings,
    params: Option<&DefaultUserParams>,
    request: &MemberRowWriteRequest<'_>,
    tables: &dyn MemberTableWrites,
) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
    if let Some(user_id) = request.new_member.user_id {
        // a supplied id is used as given and the member's email is not forwarded to the defaults
        let defaults = settings.internal_user_defaults(params, user_id, None)?;
        let create = create_data(&defaults, request.team_id)?;
        // the returned row is the upsert's snapshot, before the append below
        let returned = tables.upsert_user(&create).await?;
        tables
            .append_team_if_absent(user_id, request.team_id)
            .await?;
        return Ok(returned);
    }
    let Some(email) = request.new_member.user_email else {
        return Ok(None);
    };
    // the UUID only feeds a possible create; the lookup below decides whether it is stored
    let generated = Uuid::new_v4();
    let defaults = settings.internal_user_defaults(params, &generated.to_string(), Some(email))?;
    let mut matches = tables.find_users_by_email(email).await?.into_iter();
    match (matches.next(), matches.next()) {
        (None, _) => {
            let create = create_data(&defaults, request.team_id)?;
            Ok(tables.create_user(&create).await?)
        }
        (Some(user), None) => {
            tables
                .append_team_if_absent(&user.user_id, request.team_id)
                .await?;
            Ok(Some(user))
        }
        (Some(_), Some(_)) => Err(MemberRowWriteError::MultipleUsers),
    }
}

async fn member_budget(
    request: &MemberRowWriteRequest<'_>,
    session: Option<&DbSession<'_>>,
    budget: &dyn MemberBudgetSelection,
) -> Result<Option<String>, MemberRowWriteError> {
    // `user_api_key_dict.user_id or litellm_proxy_admin_name`: an empty id falls back to the admin name
    let actor = match request.auth_user_id {
        Some(user_id) if !user_id.is_empty() => user_id,
        _ => request.proxy_admin_name,
    };
    let budget_request = MemberBudgetRequest {
        max_budget_in_team: request.max_budget_in_team,
        allowed_models: request.allowed_models,
        budget_duration: request.budget_duration,
        default_team_budget_id: request.default_team_budget_id,
        actor,
    };
    budget.resolve(&budget_request, session).await
}

// {"teams": [team_id], **new_user_defaults}: the defaults never name teams, so the append stands.
fn create_data(
    defaults: &InternalUserDefaults,
    team_id: &str,
) -> Result<BTreeMap<String, JsonData>, MemberRowWriteError> {
    let mut create = BTreeMap::new();
    create.insert(
        "teams".to_owned(),
        JsonData::Array(vec![JsonData::String(team_id.to_owned())]),
    );
    create.extend(defaults.fields()?);
    Ok(create)
}

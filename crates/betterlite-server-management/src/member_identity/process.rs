use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;

use crate::member_identity::caller::{CallerFields, caller_fields};
use crate::member_identity::error::MemberIdentityError;
use crate::member_identity::identity::{member_already_in_team, requested_members};
use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::{MemberBudgetSelection, MemberTableWrites};
use crate::member_row_write::request::{MemberRowWriteRequest, NewMember};
use crate::member_row_write::service::add_new_member;

// _process_team_members' result: the user rows and memberships it wrote, in request order.
#[derive(Debug, Default)]
pub struct ProcessedMembers {
    pub users: Vec<LiteLLMUserTable>,
    pub memberships: Vec<LiteLLMTeamMembership>,
}

// The caller's dependencies for every add_new_member call, so the whole batch shares one transaction.
pub struct MemberWriteContext<'deps> {
    pub settings: &'deps Settings,
    pub params: Option<&'deps DefaultUserParams>,
    pub tables: &'deps dyn MemberTableWrites,
    pub budget: &'deps dyn MemberBudgetSelection,
}

// The request-level values every member's write inherits.
struct MemberDefaults<'request> {
    allowed_models: Option<&'request [String]>,
    default_team_budget_id: Option<&'request str>,
}

// _process_team_members: skip whoever the roster already has, then add the rest in request order.
pub async fn process_team_members(
    request: &TeamMemberAddRequest,
    team: &LiteLLMTeamTable,
    caller: &UserAPIKeyAuth,
    proxy_admin_name: &str,
    writes: &MemberWriteContext<'_>,
) -> Result<ProcessedMembers, MemberIdentityError> {
    let caller_view = caller_fields(caller)?;
    let defaults = member_defaults(request, team);
    let mut processed = ProcessedMembers::default();
    for member in requested_members(request) {
        if member_already_in_team(member, &team.fields.base.members_with_roles) {
            continue;
        }
        let add = member_write_request(request, member, &caller_view, proxy_admin_name, &defaults);
        // every failure, a 400 included, leaves the route a 500 with this reason
        let added = add_new_member(
            writes.settings,
            writes.params,
            &add,
            writes.tables,
            writes.budget,
        )
        .await
        .map_err(|source| add_failure(member, &request.team_id, source))?;
        processed.users.push(added.user);
        processed.memberships.push(added.membership);
    }
    Ok(processed)
}

fn member_defaults<'request>(
    request: &'request TeamMemberAddRequest,
    team: &'request LiteLLMTeamTable,
) -> MemberDefaults<'request> {
    let requested_models = request.allowed_models.as_deref();
    let team_models = team
        .fields
        .base
        .default_team_member_models
        .as_deref()
        .filter(|models| !models.is_empty());
    MemberDefaults {
        allowed_models: requested_models.or(team_models),
        default_team_budget_id: team_member_budget_id(team.fields.base.metadata.as_ref()),
    }
}

fn add_failure(member: &Member, team_id: &str, source: MemberRowWriteError) -> MemberIdentityError {
    MemberIdentityError::AddMember {
        identity: member_identity_text(member),
        team_id: team_id.to_owned(),
        source: Box::new(source),
    }
}

fn member_write_request<'borrow>(
    request: &'borrow TeamMemberAddRequest,
    member: &'borrow Member,
    caller: &'borrow CallerFields,
    proxy_admin_name: &'borrow str,
    defaults: &MemberDefaults<'borrow>,
) -> MemberRowWriteRequest<'borrow> {
    MemberRowWriteRequest {
        team_id: &request.team_id,
        new_member: NewMember {
            user_id: member.base.user_id.as_deref(),
            user_email: member.base.user_email.as_deref(),
        },
        max_budget_in_team: request.max_budget_in_team.map(Amount),
        allowed_models: defaults.allowed_models,
        budget_duration: request.budget_duration.as_deref(),
        default_team_budget_id: defaults.default_team_budget_id,
        auth_user_id: caller.user_id.as_deref(),
        proxy_admin_name,
    }
}

// complete_team_data.metadata.get("team_member_budget_id"): a value that is not text names no budget.
fn team_member_budget_id(metadata: Option<&BTreeMap<String, JsonData>>) -> Option<&str> {
    match metadata?.get("team_member_budget_id")? {
        JsonData::String(budget_id) => Some(budget_id),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => None,
    }
}

// LiteLLM renders the whole member here; plain identities keep the reason readable.
fn member_identity_text(member: &Member) -> String {
    member
        .base
        .user_id
        .as_deref()
        .or(member.base.user_email.as_deref())
        .unwrap_or("member")
        .to_owned()
}

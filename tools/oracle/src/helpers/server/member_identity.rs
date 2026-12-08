use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::member_identity::error::MemberIdentityError;
use betterlite_server_management::member_identity::identity::{
    member_already_in_team, resolve_member_identity,
};
use betterlite_server_management::member_identity::provisioning::check_member_provisioning;
use serde::Deserialize;
use serde_json::json;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    ResolveMemberIdentity(ResolveInput),
    MemberAlreadyInTeam(RosterInput),
    #[serde(rename = "validate_member_user_id_provisioning")]
    ValidateProvisioning(ProvisioningInput),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolveInput {
    member: Member,
    updated_users: Vec<LiteLLMUserTable>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RosterInput {
    member: Member,
    members_with_roles: Vec<Member>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProvisioningInput {
    members: Vec<Member>,
    existing_user_ids: Vec<String>,
    #[serde(default)]
    user_role: Option<UserRole>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::ResolveMemberIdentity(fields) => Ok(serde_json::to_value(
                resolve_member_identity(&fields.member, &fields.updated_users),
            )?),
            Input::MemberAlreadyInTeam(fields) => Ok(json!(member_already_in_team(
                &fields.member,
                &fields.members_with_roles,
            ))),
            Input::ValidateProvisioning(fields) => {
                let caller = caller(fields.user_role)?;
                let existing: BTreeSet<String> = fields.existing_user_ids.iter().cloned().collect();
                match check_member_provisioning(&fields.members, &existing, &caller) {
                    Ok(()) => Ok(json!(null)),
                    Err(error) => Err(http_error(&error)),
                }
            }
        }
    }
}

fn caller(user_role: Option<UserRole>) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields = BTreeMap::new();
    if let Some(user_role) = user_role {
        fields.insert(
            "user_role".to_owned(),
            JsonData::String(user_role.to_string()),
        );
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn http_error(error: &MemberIdentityError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "HTTPException".to_owned(),
        status: Some(error.status()),
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: error.to_string(),
    })
}

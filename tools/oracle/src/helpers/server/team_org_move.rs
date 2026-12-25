use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_model_patterns::view::DeploymentView;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::member_request_contracts::organization::OrganizationTableWithMembers;
use betterlite_server_management::team_org_move::error::TeamOrgMoveError;
use betterlite_server_management::team_org_move::validate::{
    TeamOrgMoveRouter, member_user_ids, validate_team_org_change,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
enum Call {
    ValidateTeamOrgChange(Box<ValidateCall>),
    MemberUserIds(MemberUserIdsCall),
}

#[derive(Debug, Deserialize)]
struct ValidateCall {
    team: LiteLLMTeamTable,
    organization: Value,
    #[serde(default)]
    is_proxy_admin: bool,
}

#[derive(Debug, Deserialize)]
struct MemberUserIdsCall {
    members_with_roles: Vec<Member>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut answers = Vec::with_capacity(input.calls.len());
        for call in &input.calls {
            answers.push(match call {
                Call::ValidateTeamOrgChange(validate_call) => validate(validate_call)?,
                Call::MemberUserIds(member_ids_call) => member_ids(member_ids_call),
            });
        }
        Ok(json!({ "calls": answers }))
    }
}

fn validate(call: &ValidateCall) -> Result<Value, Box<HelperError>> {
    let native: Json = serde_json::from_value(call.organization.clone())?;
    let organization = OrganizationTableWithMembers::from_value(&native).or_value_error()?;
    let view = DeploymentView::default();
    let aliases = BTreeMap::new();
    let provider = UnresolvedProviderInference;
    let router = TeamOrgMoveRouter {
        view: &view,
        global_model_aliases: &aliases,
        provider: &provider,
    };
    validate_team_org_change(&call.team, &organization, &router, call.is_proxy_admin)
        .map(Value::Bool)
        .map_err(|error| protocol_failure(&error))
}

fn member_ids(call: &MemberUserIdsCall) -> Value {
    let ids: Vec<Value> = member_user_ids(&call.members_with_roles)
        .into_iter()
        .map(Value::String)
        .collect();
    Value::Array(ids)
}

// the wire contract carries the HTTP status LiteLLM's exception exposes; class, type, param and code stay null
fn protocol_failure(error: &TeamOrgMoveError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "HTTPException".to_owned(),
        status: error.status_code().map(|code| code.as_u16()),
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

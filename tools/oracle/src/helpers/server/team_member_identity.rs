use betterlite_db::team_rows::member::Member;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::member_request_contracts::members::OneOrMany;
use betterlite_server_management::team_member_identity::duplicates::{self, DuplicateMembers};
use betterlite_server_management::team_member_identity::error::TeamMemberIdentityError;
use betterlite_server_management::team_member_identity::validation::team_call_validation_checks;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    CallValidationOne {
        connected: bool,
        team_id: Option<String>,
        member: Option<Member>,
    },
    CallValidationMany {
        connected: bool,
        team_id: Option<String>,
        members: Option<Vec<Member>>,
    },
    DuplicateCheckOne {
        member: Member,
        existing_members: Vec<Member>,
    },
    DuplicateCheckMany {
        members: Vec<Member>,
        existing_members: Vec<Member>,
    },
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::CallValidationOne {
                connected,
                team_id,
                member,
            } => validation_result(
                *connected,
                team_id.as_deref(),
                member.as_ref().map(|value| OneOrMany::One(value.clone())),
            ),
            Input::CallValidationMany {
                connected,
                team_id,
                members,
            } => validation_result(
                *connected,
                team_id.as_deref(),
                members
                    .as_ref()
                    .map(|values| OneOrMany::Many(values.clone())),
            ),
            Input::DuplicateCheckOne {
                member,
                existing_members,
            } => duplicate_result(&OneOrMany::One(member.clone()), existing_members),
            Input::DuplicateCheckMany {
                members,
                existing_members,
            } => duplicate_result(&OneOrMany::Many(members.clone()), existing_members),
        }
    }
}

fn validation_result(
    connected: bool,
    team_id: Option<&str>,
    member: Option<OneOrMany<Member>>,
) -> HelperResult {
    team_call_validation_checks(connected, team_id, member.as_ref())
        .map(|()| json!({"validated": true}))
        .map_err(|error| helper_error(&error))
}

fn duplicate_result(member: &OneOrMany<Member>, existing_members: &[Member]) -> HelperResult {
    // ast-grep-ignore: no-long-names - LiteLLM's function name
    let outcome = duplicates::team_member_add_duplication_check(member, existing_members)
        .map_err(|error| helper_error(&error))?;
    Ok(json!({"logged": outcome == DuplicateMembers::Logged}))
}

// the envelope dispatch.py builds for a raised exception: HTTPException carries status_code, ProxyException carries none
fn helper_error(error: &TeamMemberIdentityError) -> Box<HelperError> {
    let class = if error.proxy_exception().is_some() {
        "ProxyException"
    } else {
        "HTTPException"
    };
    Box::new(HelperError {
        class: class.to_owned(),
        status: error.failure().map(|failure| failure.status.as_u16()),
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

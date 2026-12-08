use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequestTeam;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    Payload,
    Assignments,
    RowTeams,
    ErrorMessage,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) function: Function,
    pub(super) users: Vec<UserInput>,
    pub(super) writes: Vec<WriteInput>,
    pub(super) failures: Vec<FailureInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UserInput {
    pub(super) index: usize,
    pub(super) user_id: String,
    pub(super) row: Value,
    pub(super) teams: Vec<NewUserRequestTeam>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WriteInput {
    pub(super) team_id: String,
    pub(super) added: Vec<String>,
    pub(super) failed: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FailureInput {
    pub(super) kind: FailureKind,
    pub(super) detail: Value,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailureKind {
    Http,
    Other,
}

pub(super) fn failure<Message>(class: &str, message: Message) -> Box<HelperError>
where
    Message: Display,
{
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_string(),
    })
}

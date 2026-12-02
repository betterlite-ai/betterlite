use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_management::user_contracts::bulk_delete::UserDeleteResult;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CallerFields {
    #[serde(default)]
    pub(crate) user_id: Option<String>,
    #[serde(default)]
    pub(crate) user_role: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct BatchValue {
    pub(crate) results: Vec<UserDeleteResult>,
    pub(crate) effects: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct ProblemValue {
    pub(crate) problem: ProblemFields,
}

#[derive(Serialize)]
pub(crate) struct ProblemFields {
    pub(crate) status: u16,
    #[serde(rename = "type")]
    pub(crate) problem_type: String,
    pub(crate) detail: String,
}

// a post-commit failure keeps the effects of the steps that ran before it
#[derive(Serialize)]
pub(crate) struct FailureValue {
    pub(crate) failure: String,
    pub(crate) effects: Vec<String>,
}

// the request reads the same two caller fields the route hands the service
pub(crate) fn caller_auth(caller: &CallerFields) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(user_id) = &caller.user_id {
        fields.insert("user_id".to_owned(), JsonData::String(user_id.clone()));
    }
    if let Some(user_role) = &caller.user_role {
        fields.insert("user_role".to_owned(), JsonData::String(user_role.clone()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(|error| {
        Box::new(HelperError {
            class: "AuthError".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: error.to_string(),
        })
    })
}

pub(crate) fn runtime_error<E>(error: E) -> Box<HelperError>
where
    E: Display,
{
    Box::new(HelperError {
        class: "RuntimeError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

mod answers;
mod support;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use tokio::runtime::Builder;

use self::answers::answer;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    TeamModelAdd(MutationCall),
    TeamModelDelete(MutationCall),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MutationCall {
    has_database: bool,
    #[serde(default)]
    team: Option<TeamInput>,
    request: RequestInput,
    caller: CallerInput,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamInput {
    team_id: String,
    models: Option<Vec<String>>,
    #[serde(default)]
    organization_id: Option<String>,
    #[serde(default)]
    team_admin: Option<String>,
    #[serde(default)]
    litellm_model_table: bool,
    #[serde(default)]
    object_permission: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestInput {
    team_id: String,
    models: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallerInput {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<String>,
    #[serde(default)]
    org_admin: bool,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure("RuntimeError", error.to_string()))?;
        runtime.block_on(answer(input))
    }
}

pub(super) fn failure(class: &str, message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

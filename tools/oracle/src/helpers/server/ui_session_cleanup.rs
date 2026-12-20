mod answers;
mod support;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tokio::runtime::Builder;

use self::answers::answer;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    calls: Vec<CallInput>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CallInput {
    now: DateTime<Utc>,
    batch_size: i64,
    rows: Vec<RowInput>,
    lock: LockMode,
    delete: DeleteInput,
    hook: HookInput,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RowInput {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DeleteInput {
    response: JsonData,
    rows: Vec<RowInput>,
    failure: DeleteFailure,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HookInput {
    failure: HookFailure,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LockMode {
    Absent,
    NoCache,
    DeniedFalse,
    DeniedNull,
    Acquired,
    ReleaseFails,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeleteFailure {
    #[serde(rename = "none")]
    Clean,
    Raced,
    Failed,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HookFailure {
    #[serde(rename = "none")]
    Clean,
    Failed,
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

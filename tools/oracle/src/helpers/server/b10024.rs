use std::collections::BTreeMap;

use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::scim_access_reconciliation::membership::error::{
    RosterWriteError, RosterWriteFailure, ScimRosterSyncError, roster_write_status,
};
use betterlite_server_management::team_member_writes::error::{InternalFailure, MemberWriteError};
use serde::{Deserialize, Serialize};

mod tests;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
pub(crate) struct Failure {
    description: String,
    status_code: u16,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    #[serde(default)]
    failures: Option<Vec<Failure>>,
    #[serde(default)]
    attempted: Option<usize>,
    #[serde(default)]
    http_status: Option<u16>,
    #[serde(default)]
    proxy_code: Option<String>,
}

#[derive(Debug, Serialize)]
struct BatchAnswer {
    status_code: u16,
    text: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        if let (Some(failures), Some(attempted)) = (&input.failures, input.attempted) {
            return batch_answer(failures, attempted);
        }
        if let Some(status) = input.http_status {
            return status_answer(http_error(status));
        }
        if let Some(code) = input.proxy_code.as_deref() {
            return status_answer(proxy_error(code));
        }
        status_answer(other_error())
    }
}

// SCIMRosterSyncError: the status the batch reports and the text naming every failed write.
fn batch_answer(failures: &[Failure], attempted: usize) -> HelperResult {
    let error = ScimRosterSyncError {
        failures: failures
            .iter()
            .map(|failure| RosterWriteFailure {
                description: failure.description.clone(),
                status_code: failure.status_code,
            })
            .collect(),
        attempted,
    };
    serde_json::to_value(BatchAnswer {
        status_code: error.status_code(),
        text: error.to_string(),
    })
    .or_config_error()
}

// _roster_write_status: the one number the error step answers with.
fn status_answer(error: RosterWriteError) -> HelperResult {
    let status = roster_write_status(&error);
    serde_json::to_value(status).or_config_error()
}

// FastAPI's HTTPException with a bare string detail.
fn http_error(status: u16) -> RosterWriteError {
    RosterWriteError::Add(MemberWriteError::Text {
        status,
        message: String::from("failed"),
    })
}

// ProxyException(message="failed", type="failed", param=None, code=proxy_code).
fn proxy_error(code: &str) -> RosterWriteError {
    RosterWriteError::Add(MemberWriteError::Proxy(Box::new(ProxyException {
        message: String::from("failed"),
        error_type: String::from("failed"),
        param: None,
        code: code.to_owned(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    })))
}

// any other exception, which _roster_write_status answers 500 for.
fn other_error() -> RosterWriteError {
    RosterWriteError::Add(MemberWriteError::Internal(InternalFailure::TeamRow))
}

use std::collections::BTreeMap;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Runtime};

#[path = "auth_common_checks/doubles.rs"]
mod doubles;

#[path = "auth_common_checks/storage.rs"]
mod storage;

#[path = "auth_common_checks/wiring.rs"]
mod wiring;

use wiring::run_check;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    checks: Vec<Check>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    scenario: String,
    model: String,
    #[serde(default)]
    team: Option<LiteLLMTeamTable>,
    #[serde(default)]
    token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    membership: Option<LiteLLMTeamMembership>,
    #[serde(default)]
    access_group: Option<AccessGroupTable>,
    #[serde(default)]
    agent: Option<AgentResponse>,
    #[serde(default)]
    skip_budget_checks: bool,
}

#[derive(Debug, Serialize)]
struct CheckView {
    scenario: String,
    allowed: bool,
    error: Option<DenialView>,
}

#[derive(Debug, Serialize)]
struct DenialView {
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let views: Vec<CheckView> = input
            .checks
            .iter()
            .map(|check| answer(check, &runtime))
            .collect();
        serde_json::to_value(views).or_value_error()
    }
}

fn answer(check: &Check, runtime: &Runtime) -> CheckView {
    match runtime.block_on(run_check(check)) {
        Ok(()) => view(check, None),
        Err(error) => view(check, Some(&error)),
    }
}

fn view(check: &Check, error: Option<&CommonChecksError>) -> CheckView {
    let denial = error.and_then(denial);
    CheckView {
        scenario: check.scenario.clone(),
        allowed: denial.is_none() && error.is_none(),
        error: denial,
    }
}

// the blocked team raises an ordinary exception, which this component does not envelope
fn denial(error: &CommonChecksError) -> Option<DenialView> {
    match error {
        CommonChecksError::Failure(failure) => {
            if matches!(failure.as_ref(), AuthFailure::Other { .. }) {
                return None;
            }
            Some(denial_of(as_proxy_exception(failure).exception()))
        }
        CommonChecksError::Proxy(exception) => Some(denial_of(exception)),
        CommonChecksError::Spend(_) => None,
    }
}

fn denial_of(exception: &ProxyException) -> DenialView {
    DenialView {
        error_type: exception.error_type.clone(),
        param: exception.param.clone(),
        code: exception.code.clone(),
    }
}

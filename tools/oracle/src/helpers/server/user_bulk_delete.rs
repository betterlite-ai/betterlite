use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::user_bulk_delete::error::UserBatchError;
use betterlite_server_management::user_bulk_delete::fixtures::batch::{BatchFixture, fixture};
use betterlite_server_management::user_bulk_delete::fixtures::memory::{FailurePoint, MemorySeed};
use betterlite_server_management::user_bulk_delete::service::ChangeContext;
use betterlite_server_management::user_contracts::bulk_delete::{
    BulkDeleteUserRequest, UserDeleteResult,
};
use serde::Deserialize;
use tokio::runtime::Builder;

#[path = "user_bulk_delete/fixtures/support.rs"]
mod fixtures;

use self::fixtures::{
    BatchValue, CallerFields, FailureValue, ProblemFields, ProblemValue, caller_auth, runtime_error,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    caller: CallerFields,
    user_ids: Vec<String>,
    database: MemorySeed,
    #[serde(default)]
    failures: Vec<FailurePoint>,
    #[serde(default)]
    fail_user: Option<String>,
    #[serde(default)]
    changed_by: Option<String>,
    #[serde(default)]
    admin_name: Option<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let batch_fixture = fixture(
            input.database.clone(),
            input.failures.iter().copied().collect(),
            input.fail_user.clone(),
        );
        let auth = caller_auth(&input.caller)?;
        let change = ChangeContext {
            admin_name: input.admin_name.as_deref(),
            changed_by: input.changed_by.as_deref(),
        };
        let request = BulkDeleteUserRequest {
            user_ids: input.user_ids.clone(),
        };
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(runtime_error)?;
        let service = batch_fixture.service();
        let outcome = runtime.block_on(service.bulk_delete_users(&request, &auth, &change));
        outcome_result(outcome, &batch_fixture)
    }
}

fn outcome_result(
    outcome: Result<Vec<UserDeleteResult>, UserBatchError>,
    fixture: &BatchFixture,
) -> HelperResult {
    match outcome {
        Ok(results) => {
            let effects = fixture.effects.events();
            serde_json::to_value(BatchValue { results, effects }).or_value_error()
        }
        Err(UserBatchError::Problem(problem)) => {
            let detail = problem.0;
            let value = ProblemValue {
                problem: ProblemFields {
                    status: detail.status,
                    problem_type: detail.r#type,
                    detail: detail.detail,
                },
            };
            serde_json::to_value(value).or_value_error()
        }
        Err(error) => {
            let failure = error.to_string();
            let effects = fixture.effects.events();
            serde_json::to_value(FailureValue { failure, effects }).or_value_error()
        }
    }
}

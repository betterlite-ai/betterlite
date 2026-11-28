use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::user_bulk_delete::error::UserBatchError;
use betterlite_server::user_bulk_delete::fixtures::fixture;
use betterlite_server::user_bulk_delete::fixtures::memory::{FailurePoint, MemorySeed};
use betterlite_server::user_bulk_delete::service::ChangeContext;
use betterlite_server::user_contracts::bulk_delete::BulkDeleteUserRequest;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CallerFields {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    user_role: Option<String>,
}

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

#[derive(Serialize)]
struct BatchValue {
    results: Vec<betterlite_server::user_contracts::bulk_delete::UserDeleteResult>,
    effects: Vec<String>,
}

#[derive(Serialize)]
struct ProblemValue {
    problem: ProblemFields,
}

#[derive(Serialize)]
struct ProblemFields {
    status: u16,
    #[serde(rename = "type")]
    problem_type: String,
    detail: String,
}

// a post-commit failure keeps the effects of the steps that ran before it
#[derive(Serialize)]
struct FailureValue {
    failure: String,
    effects: Vec<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let fixture = fixture(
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
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(runtime_error)?;
        match runtime.block_on(
            fixture
                .service()
                .bulk_delete_users(&request, &auth, &change),
        ) {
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
}

// the request reads the same two caller fields the route hands the service
fn caller_auth(caller: &CallerFields) -> Result<UserAPIKeyAuth, Box<HelperError>> {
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

fn runtime_error(error: std::io::Error) -> Box<HelperError> {
    Box::new(HelperError {
        class: "RuntimeError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

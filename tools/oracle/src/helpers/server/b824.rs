mod fakes;
use self::fakes::{FakeCache, FakeDatabase, FakeReload, RouterNames};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_group_data::errors::GroupDataError;
use betterlite_server_management::model_group_data::ports::ModelNameSource;
use betterlite_server_management::model_group_data::types::DeploymentRow;
use betterlite_server_management::model_group_write::create::create_model_group;
use betterlite_server_management::model_group_write::delete::delete_access_group;
use betterlite_server_management::model_group_write::failure::WriteFailure;
use betterlite_server_management::model_group_write::ports::NameCheck;
use betterlite_server_management::model_group_write::types::{
    NewModelGroupRequest, UpdateModelGroupRequest,
};
use betterlite_server_management::model_group_write::update::update_access_group;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::runtime::Builder;
pub(crate) struct Op;
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    function: Function,
    access_group: String,
    model_names: Option<Vec<String>>,
    model_ids: Option<Vec<String>>,
    database: bool,
    deployments: Vec<DeploymentRow>,
    hide_from_first_read: Vec<String>,
    budget_rows: Vec<String>,
    budgets: Vec<String>,
    router_model_names: Option<Vec<String>>,
    live_before: Vec<String>,
    reload_still_desired: Option<Vec<String>>,
    reload_live_after: Option<Vec<String>>,
}
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    Create,
    Update,
    Delete,
}
impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build()?;
        runtime.block_on(async {
            let mut answers = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok(json!(answers))
        })
    }
}
async fn answer(call: &Call) -> HelperResult {
    let database = FakeDatabase::from_call(call);
    let cache = FakeCache {
        journal: Arc::clone(&database.journal),
    };
    let names_source = call.router_model_names.clone().map(RouterNames);
    let names = NameCheck {
        source: names_source
            .as_ref()
            .map(|source: &RouterNames| -> &dyn ModelNameSource { source }),
        read_through: None,
    };
    let reload = FakeReload {
        journal: Arc::clone(&database.journal),
        router_present: call.router_model_names.is_some(),
        database_present: call.database,
        before: call.live_before.iter().cloned().collect(),
        outcome: ReconcileOutcome {
            still_desired: call
                .reload_still_desired
                .as_ref()
                .map(|ids| ids.iter().cloned().collect()),
            live_after: call
                .reload_live_after
                .as_ref()
                .map(|ids| ids.iter().cloned().collect()),
        },
    };
    let database_handle = call.database.then_some(&database);
    let (status, body) = answer_write(call, database_handle, &cache, names, &reload).await?;
    Ok(json!({"status": status, "body": body, "effects": database.effects()}))
}

async fn answer_write(
    call: &Call,
    database: Option<&FakeDatabase>,
    cache: &FakeCache,
    names: NameCheck<'_>,
    reload: &FakeReload,
) -> Result<(u16, Value), Box<HelperError>> {
    match call.function {
        Function::Create => {
            let request = NewModelGroupRequest {
                access_group: call.access_group.clone(),
                model_names: call.model_names.clone(),
                model_ids: call.model_ids.clone(),
            };
            answered(create_model_group(&request, database, names, reload).await)
        }
        Function::Update => {
            let request = UpdateModelGroupRequest {
                model_names: call.model_names.clone(),
                model_ids: call.model_ids.clone(),
            };
            answered(
                update_access_group(&call.access_group, &request, database, names, reload).await,
            )
        }
        Function::Delete => {
            answered(delete_access_group(&call.access_group, database, cache, reload).await)
        }
    }
}
fn answered<Body>(result: Result<Body, WriteFailure>) -> Result<(u16, Value), Box<HelperError>>
where
    Body: Serialize,
{
    match result {
        Ok(body) => Ok((200_u16, serde_json::to_value(body)?)),
        Err(WriteFailure::Answer(answer)) => Ok((
            answer.status.as_u16(),
            json!({"detail": {"error": answer.message}}),
        )),
        Err(WriteFailure::Escaped(error)) => Err(escaped(&error)),
    }
}
fn escaped(error: &GroupDataError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "Escaped".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

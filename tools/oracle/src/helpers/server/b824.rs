mod fakes;
use self::fakes::{FakeCache, FakeDatabase, FakeReload, RouterNames};
use betterlite_models::decisions::Json;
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
use serde::Deserialize;
use serde_json::{Value, json};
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
    #[serde(default)]
    model_names: Option<Vec<String>>,
    #[serde(default)]
    model_ids: Option<Vec<String>>,
    database: bool,
    #[serde(default)]
    deployments: Vec<DeploymentInput>,
    #[serde(default)]
    hide_from_first_read: Vec<String>,
    #[serde(default)]
    budget_rows: Vec<String>,
    #[serde(default)]
    budgets: Vec<String>,
    #[serde(default)]
    router_model_names: Option<Vec<String>>,
    #[serde(default)]
    live_before: Vec<String>,
    #[serde(default)]
    reload_still_desired: Option<Vec<String>>,
    #[serde(default)]
    reload_live_after: Option<Vec<String>>,
}
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    Create,
    Update,
    Delete,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentInput {
    model_id: String,
    model_name: String,
    #[serde(default)]
    model_info: Option<Json>,
}
impl DeploymentInput {
    fn row(&self) -> DeploymentRow {
        DeploymentRow {
            model_id: self.model_id.clone(),
            model_name: self.model_name.clone(),
            model_info: self.model_info.clone(),
        }
    }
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
    let journal = database.journal.clone();
    let cache = FakeCache {
        journal: journal.clone(),
    };
    let names_source = call
        .router_model_names
        .as_ref()
        .map(|names| RouterNames(names.clone()));
    let names = NameCheck {
        source: names_source
            .as_ref()
            .map(|source: &RouterNames| -> &dyn ModelNameSource { source }),
        read_through: None,
    };
    let reload = FakeReload::from_call(call, journal);
    let database_handle = call.database.then_some(&database);
    let (status, body) = match call.function {
        Function::Create => create_answer(call, database_handle, names, &reload).await,
        Function::Update => update_answer(call, database_handle, names, &reload).await,
        Function::Delete => delete_answer(call, database_handle, &cache, &reload).await,
    }?;
    let effects = database.effects();
    Ok(json!({"status": status, "body": body, "effects": effects}))
}

async fn create_answer(
    call: &Call,
    database: Option<&FakeDatabase>,
    names: NameCheck<'_>,
    reload: &FakeReload,
) -> Result<(u16, Value), Box<HelperError>> {
    let request = NewModelGroupRequest {
        access_group: call.access_group.clone(),
        model_names: call.model_names.clone(),
        model_ids: call.model_ids.clone(),
    };
    match create_model_group(&request, database, names, reload).await {
        Ok(response) => Ok((200_u16, serde_json::to_value(response)?)),
        Err(failure) => failure_answer(failure),
    }
}

async fn update_answer(
    call: &Call,
    database: Option<&FakeDatabase>,
    names: NameCheck<'_>,
    reload: &FakeReload,
) -> Result<(u16, Value), Box<HelperError>> {
    let request = UpdateModelGroupRequest {
        model_names: call.model_names.clone(),
        model_ids: call.model_ids.clone(),
    };
    match update_access_group(&call.access_group, &request, database, names, reload).await {
        Ok(response) => Ok((200_u16, serde_json::to_value(response)?)),
        Err(failure) => failure_answer(failure),
    }
}

async fn delete_answer(
    call: &Call,
    database: Option<&FakeDatabase>,
    cache: &FakeCache,
    reload: &FakeReload,
) -> Result<(u16, Value), Box<HelperError>> {
    match delete_access_group(&call.access_group, database, cache, reload).await {
        Ok(response) => Ok((200_u16, serde_json::to_value(response)?)),
        Err(failure) => failure_answer(failure),
    }
}
fn failure_answer(failure: WriteFailure) -> Result<(u16, Value), Box<HelperError>> {
    match failure {
        WriteFailure::Answer(answer) => Ok((
            answer.status.as_u16(),
            json!({"detail": {"error": answer.message}}),
        )),
        WriteFailure::Escaped(error) => Err(escaped(error)),
    }
}
fn escaped(error: GroupDataError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "Escaped".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

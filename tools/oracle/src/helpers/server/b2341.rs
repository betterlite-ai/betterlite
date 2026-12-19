use std::future::{Future, Ready, ready};

use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::model_group_data::errors::{GroupDataError, HttpFailure};
use betterlite_server_management::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase,
};
use betterlite_server_management::model_group_data::types::{
    BudgetRow, DeploymentRow, GroupBudgetRow,
};
use betterlite_server_management::model_group_read::info::get_access_group_info;
use betterlite_server_management::model_group_read::list::list_access_groups;
use rust_decimal::Decimal;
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
    access_group: Option<String>,
    database: bool,
    deployments: Vec<DeploymentInput>,
    budget_rows: Vec<LinkInput>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    List,
    Info,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentInput {
    model_name: String,
    access_groups: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkInput {
    access_group_name: String,
    #[serde(with = "rust_decimal::serde::float")]
    spend: Decimal,
    budget_id: Option<String>,
    budget: Option<BudgetInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetInput {
    budget_id: String,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    soft_budget: Option<Decimal>,
    budget_duration: Option<String>,
    budget_reset_at: Option<Timestamp>,
}

// Stands in for the two tables; the case gives the rows the fakes return.
struct FakeDatabase {
    deployments: Vec<DeploymentRow>,
    budget_rows: Vec<GroupBudgetRow>,
}

impl FakeDatabase {
    fn from_call(call: &Call) -> Self {
        let deployments = call
            .deployments
            .iter()
            .enumerate()
            .map(|(index, deployment)| DeploymentRow {
                model_id: format!("deployment-{index}"),
                model_name: deployment.model_name.clone(),
                model_info: deployment.access_groups.as_ref().map(|members| {
                    let tagged = members.iter().cloned().map(Json::Text).collect();
                    Json::Object(JsonObject::from([(
                        "access_groups".to_owned(),
                        Json::List(tagged),
                    )]))
                }),
            })
            .collect();
        let budget_rows = call.budget_rows.iter().map(link_row).collect();
        Self {
            deployments,
            budget_rows,
        }
    }
}

fn link_row(input: &LinkInput) -> GroupBudgetRow {
    GroupBudgetRow {
        access_group_name: input.access_group_name.clone(),
        spend: Some(input.spend),
        budget_id: input.budget_id.clone(),
        litellm_budget_table: input.budget.as_ref().map(budget_row),
    }
}

fn budget_row(input: &BudgetInput) -> BudgetRow {
    BudgetRow {
        budget_id: input.budget_id.clone(),
        max_budget: input.max_budget,
        soft_budget: input.soft_budget,
        budget_duration: input.budget_duration.clone(),
        budget_reset_at: input.budget_reset_at,
    }
}

fn with_include(row: &GroupBudgetRow, include: BudgetInclude) -> GroupBudgetRow {
    let mut found = row.clone();
    if !include.litellm_budget_table {
        found.litellm_budget_table = None;
    }
    found
}

fn budget_rows_with_include(
    rows: &[GroupBudgetRow],
    include: BudgetInclude,
) -> Vec<GroupBudgetRow> {
    let mut mapped = Vec::with_capacity(rows.len());
    for row in rows {
        mapped.push(with_include(row, include));
    }
    mapped
}

// The read handlers never write, so every write path answers as a broken database.
fn never_written<T>() -> Ready<Result<T, GroupDataError>> {
    ready(Err(GroupDataError::Runtime {
        message: "the read handlers never write".to_owned(),
    }))
}

impl GroupDatabase for FakeDatabase {
    fn deployment_find_many(
        &self,
        _model_names: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<DeploymentRow>, GroupDataError>> + Send {
        ready(Ok(self.deployments.clone()))
    }

    fn deployment_find_unique(
        &self,
        _model_id: &str,
    ) -> impl Future<Output = Result<Option<DeploymentRow>, GroupDataError>> + Send {
        ready(Ok(None))
    }

    fn update_model_info(
        &self,
        _model_id: &str,
        _model_info: &str,
    ) -> impl Future<Output = Result<(), GroupDataError>> + Send {
        never_written()
    }

    fn budget_find_unique(
        &self,
        access_group: &str,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        let found = budget_rows_with_include(&self.budget_rows, include)
            .into_iter()
            .find(|row| row.access_group_name == access_group);
        ready(Ok(found))
    }

    fn budget_find_many(
        &self,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<Vec<GroupBudgetRow>, GroupDataError>> + Send {
        ready(Ok(budget_rows_with_include(&self.budget_rows, include)))
    }

    fn budget_upsert(
        &self,
        _create: &GroupBudgetCreate,
        _update: &GroupBudgetUpdate,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<GroupBudgetRow, GroupDataError>> + Send {
        never_written()
    }

    fn budget_delete(
        &self,
        _access_group: &str,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        never_written()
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
    let database = call.database.then(|| FakeDatabase::from_call(call));
    let body = match call.function {
        Function::List => match list_access_groups(database.as_ref()).await {
            Ok(response) => serde_json::to_value(response)?,
            Err(failure) => return Ok(failure_answer(&failure)),
        },
        Function::Info => {
            let Some(access_group) = call.access_group.as_deref() else {
                return Err(Box::new(HelperError {
                    class: "InvalidInput".to_owned(),
                    status: None,
                    error_type: None,
                    param: None,
                    code: None,
                    message: "an info call needs an access_group".to_owned(),
                }));
            };
            match get_access_group_info(database.as_ref(), access_group).await {
                Ok(info) => serde_json::to_value(info)?,
                Err(failure) => return Ok(failure_answer(&failure)),
            }
        }
    };
    // FastAPI's success answer: 200 and the response model's JSON.
    Ok(json!({"status": 200_u16, "body": body}))
}

// FastAPI's HTTPException answer: the status plus {"detail": {"error": message}}.
fn failure_answer(failure: &HttpFailure) -> Value {
    json!({
        "status": failure.status.as_u16(),
        "body": {"detail": {"error": failure.message.as_str()}},
    })
}

#![cfg(test)]

use std::future::{Future, ready};
use std::sync::{Mutex, MutexGuard};

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;

use super::info::get_access_group_info;
use super::list::list_access_groups;
use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase,
};
use crate::model_group_data::types::{BudgetRow, DeploymentRow, GroupBudgetRow};

struct ScriptedState {
    deployments: Vec<DeploymentRow>,
    budgets: Vec<GroupBudgetRow>,
    deployment_failure: Option<Failure>,
    budget_failure: Option<Failure>,
    reads: Vec<Read>,
    budget_unique_reads: Vec<String>,
}

// Which table a read opened, in the order the handler opened them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    Deployments,
    Budgets,
}

enum Failure {
    Http(HttpFailure),
    Runtime(String),
}

impl Failure {
    fn error(&self) -> GroupDataError {
        match self {
            Self::Http(failure) => GroupDataError::Http(failure.clone()),
            Self::Runtime(message) => GroupDataError::Runtime {
                message: message.clone(),
            },
        }
    }
}

// Stands in for the two tables: the rows in given order, the reads counted, and one failure per table.
struct ScriptedDatabase {
    state: Mutex<ScriptedState>,
}

impl ScriptedDatabase {
    fn new(deployments: Vec<DeploymentRow>, budgets: Vec<GroupBudgetRow>) -> Self {
        Self {
            state: Mutex::new(ScriptedState {
                deployments,
                budgets,
                deployment_failure: None,
                budget_failure: None,
                reads: Vec::new(),
                budget_unique_reads: Vec::new(),
            }),
        }
    }

    fn fail_deployments(&self, failure: Failure) {
        let mut state = self.state.lock().expect("scripted database");
        state.deployment_failure = Some(failure);
    }

    fn fail_budgets(&self, failure: Failure) {
        let mut state = self.state.lock().expect("scripted database");
        state.budget_failure = Some(failure);
    }

    fn reads(&self) -> Vec<Read> {
        let state = self.state.lock().expect("scripted database");
        state.reads.clone()
    }

    fn budget_unique_reads(&self) -> Vec<String> {
        let state = self.state.lock().expect("scripted database");
        state.budget_unique_reads.clone()
    }

    // A poisoned fake reads as a database failure rather than panicking inside a read.
    fn lock(&self) -> Result<MutexGuard<'_, ScriptedState>, GroupDataError> {
        self.state
            .lock()
            .map_err(|poisoned| GroupDataError::Runtime {
                message: format!("scripted database poisoned: {poisoned}"),
            })
    }

    fn deployments_read(&self) -> Result<Vec<DeploymentRow>, GroupDataError> {
        let mut state = self.lock()?;
        state.reads.push(Read::Deployments);
        outcome(state.deployment_failure.as_ref(), state.deployments.clone())
    }

    fn budgets_read(&self, include: BudgetInclude) -> Result<Vec<GroupBudgetRow>, GroupDataError> {
        let mut state = self.lock()?;
        state.reads.push(Read::Budgets);
        outcome(
            state.budget_failure.as_ref(),
            with_include_all(&state.budgets, include),
        )
    }

    fn budget_unique_read(
        &self,
        access_group: &str,
        include: BudgetInclude,
    ) -> Result<Option<GroupBudgetRow>, GroupDataError> {
        let mut state = self.lock()?;
        state.reads.push(Read::Budgets);
        state.budget_unique_reads.push(access_group.to_owned());
        let found = with_include_all(&state.budgets, include)
            .into_iter()
            .find(|row| row.access_group_name == access_group);
        outcome(state.budget_failure.as_ref(), found)
    }
}

fn with_include(row: &GroupBudgetRow, include: BudgetInclude) -> GroupBudgetRow {
    let mut found = row.clone();
    if !include.litellm_budget_table {
        found.litellm_budget_table = None;
    }
    found
}

fn with_include_all(rows: &[GroupBudgetRow], include: BudgetInclude) -> Vec<GroupBudgetRow> {
    rows.iter().map(|row| with_include(row, include)).collect()
}

fn outcome<T>(failure: Option<&Failure>, rows: T) -> Result<T, GroupDataError> {
    failure.map_or_else(|| Ok(rows), |recorded| Err(recorded.error()))
}

fn not_a_writer() -> GroupDataError {
    GroupDataError::Runtime {
        message: "the read handlers never write".to_owned(),
    }
}

impl GroupDatabase for ScriptedDatabase {
    fn deployment_find_many(
        &self,
        _model_names: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<DeploymentRow>, GroupDataError>> + Send {
        ready(self.deployments_read())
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
        ready(Err(not_a_writer()))
    }

    fn budget_find_unique(
        &self,
        access_group: &str,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        ready(self.budget_unique_read(access_group, include))
    }

    fn budget_find_many(
        &self,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<Vec<GroupBudgetRow>, GroupDataError>> + Send {
        ready(self.budgets_read(include))
    }

    fn budget_upsert(
        &self,
        _create: &GroupBudgetCreate,
        _update: &GroupBudgetUpdate,
        _include: BudgetInclude,
    ) -> impl Future<Output = Result<GroupBudgetRow, GroupDataError>> + Send {
        ready(Err(not_a_writer()))
    }

    fn budget_delete(
        &self,
        _access_group: &str,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        ready(Err(not_a_writer()))
    }
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn tagged(model_id: &str, model_name: &str, access_groups: &[&str]) -> DeploymentRow {
    let groups = Json::List(
        access_groups
            .iter()
            .map(|group| Json::Text((*group).to_owned()))
            .collect(),
    );
    DeploymentRow {
        model_id: model_id.to_owned(),
        model_name: model_name.to_owned(),
        model_info: Some(Json::Object(JsonObject::from([(
            "access_groups".to_owned(),
            groups,
        )]))),
    }
}

fn capped_budget() -> BudgetRow {
    BudgetRow {
        budget_id: "budget-1".to_owned(),
        max_budget: Some(Decimal::new(100, 1)),
        soft_budget: Some(Decimal::new(80, 1)),
        budget_duration: Some("30d".to_owned()),
        budget_reset_at: Some(Timestamp::Naive(
            "2026-01-01T00:00:00".parse().expect("a naive timestamp"),
        )),
    }
}

fn linked(
    access_group: &str,
    spend: Decimal,
    budget_id: Option<&str>,
    budget: Option<BudgetRow>,
) -> GroupBudgetRow {
    GroupBudgetRow {
        access_group_name: access_group.to_owned(),
        spend: Some(spend),
        budget_id: budget_id.map(str::to_owned),
        litellm_budget_table: budget,
    }
}

#[tokio::test]
async fn list_sorted_and_empty() {
    let database = ScriptedDatabase::new(
        vec![
            tagged("d1", "model-b", &["zeta"]),
            tagged("d2", "model-a", &["alpha"]),
            tagged("d3", "model-b", &["alpha"]),
        ],
        Vec::new(),
    );
    let response = list_access_groups(Some(&database))
        .await
        .expect("the group list");
    assert_eq!(
        response
            .access_groups
            .iter()
            .map(|group| group.access_group.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "zeta"]
    );
    assert_eq!(
        response.access_groups[0].model_names,
        names(&["model-a", "model-b"])
    );
    assert_eq!(response.access_groups[0].deployment_count, 2);
    assert_eq!(response.access_groups[0].spend, Some(Decimal::ZERO));
    assert_eq!(response.access_groups[0].budget, None);
    assert_eq!(response.access_groups[1].deployment_count, 1);

    let empty = ScriptedDatabase::new(Vec::new(), Vec::new());
    let empty_response = list_access_groups(Some(&empty))
        .await
        .expect("the empty group list");
    assert!(empty_response.access_groups.is_empty());
    assert_eq!(
        serde_json::to_string(&empty_response).expect("the list JSON"),
        r#"{"access_groups":[]}"#
    );
}

#[tokio::test]
async fn budget_only_group_hidden() {
    let database = ScriptedDatabase::new(
        vec![tagged("d1", "model-a", &["visible"])],
        vec![linked("orphan", Decimal::new(55, 1), None, None)],
    );
    let response = list_access_groups(Some(&database))
        .await
        .expect("the group list");
    assert_eq!(response.access_groups.len(), 1);
    assert_eq!(response.access_groups[0].access_group, "visible");
    assert_eq!(database.reads(), vec![Read::Deployments, Read::Budgets]);
}

#[tokio::test]
async fn joined_budget_states() {
    let database = ScriptedDatabase::new(
        vec![
            tagged("d1", "model-a", &["alpha"]),
            tagged("d2", "model-b", &["beta"]),
            tagged("d3", "model-c", &["gamma"]),
        ],
        vec![
            linked(
                "alpha",
                Decimal::new(125, 2),
                Some("budget-1"),
                Some(capped_budget()),
            ),
            linked("gamma", Decimal::new(45, 1), Some("missing"), None),
        ],
    );
    let response = list_access_groups(Some(&database))
        .await
        .expect("the group list");
    let groups = response.access_groups;
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].access_group, "alpha");
    assert_eq!(groups[0].spend, Some(Decimal::new(125, 2)));
    assert_eq!(
        groups[0]
            .budget
            .as_ref()
            .map(|budget| budget.budget_id.as_str()),
        Some("budget-1")
    );
    assert_eq!(groups[1].access_group, "beta");
    assert_eq!(groups[1].spend, Some(Decimal::ZERO));
    assert_eq!(groups[1].budget, None);
    assert_eq!(groups[2].access_group, "gamma");
    assert_eq!(groups[2].spend, Some(Decimal::new(45, 1)));
    assert_eq!(groups[2].budget, None);
}

#[tokio::test]
async fn list_wraps_inner_http_exception() {
    let deployments_failed =
        ScriptedDatabase::new(vec![tagged("d1", "model-a", &["alpha"])], Vec::new());
    deployments_failed.fail_deployments(Failure::Http(HttpFailure {
        status: StatusCode::IM_A_TEAPOT,
        message: "inner failure".to_owned(),
    }));
    let failure = list_access_groups(Some(&deployments_failed))
        .await
        .expect_err("the wrapped failure");
    assert_eq!(failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        failure.message,
        "Failed to list access groups: inner failure"
    );

    let budgets_failed =
        ScriptedDatabase::new(vec![tagged("d1", "model-a", &["alpha"])], Vec::new());
    budgets_failed.fail_budgets(Failure::Http(HttpFailure {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "budget read failed".to_owned(),
    }));
    let wrapped = list_access_groups(Some(&budgets_failed))
        .await
        .expect_err("the wrapped failure");
    assert_eq!(wrapped.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        wrapped.message,
        "Failed to list access groups: budget read failed"
    );
}

#[tokio::test]
async fn info_exact_name_missing() {
    let database = ScriptedDatabase::new(
        vec![tagged("d1", "model-a", &["present"])],
        vec![linked("present", Decimal::ZERO, None, None)],
    );
    let failure = get_access_group_info(Some(&database), "absent")
        .await
        .expect_err("the missing group");
    assert_eq!(failure.status, StatusCode::NOT_FOUND);
    assert_eq!(failure.message, "Access group 'absent' not found");
    assert_eq!(database.reads(), vec![Read::Deployments]);
    assert!(database.budget_unique_reads().is_empty());
}

#[tokio::test]
async fn info_joined_budget() {
    let database = ScriptedDatabase::new(
        vec![
            tagged("d1", "model-b", &["alpha"]),
            tagged("d2", "model-a", &["alpha"]),
        ],
        vec![linked(
            "alpha",
            Decimal::new(25, 1),
            Some("budget-1"),
            Some(capped_budget()),
        )],
    );
    let info = get_access_group_info(Some(&database), "alpha")
        .await
        .expect("the group info");
    assert_eq!(info.access_group, "alpha");
    assert_eq!(info.model_names, names(&["model-a", "model-b"]));
    assert_eq!(info.deployment_count, 2);
    assert_eq!(info.spend, Some(Decimal::new(25, 1)));
    assert_eq!(
        info.budget.as_ref().map(|budget| budget.budget_id.as_str()),
        Some("budget-1")
    );
    assert_eq!(database.budget_unique_reads(), names(&["alpha"]));
}

#[tokio::test]
async fn info_exception_mapping() {
    let deployments_failed = ScriptedDatabase::new(Vec::new(), Vec::new());
    deployments_failed.fail_deployments(Failure::Http(HttpFailure {
        status: StatusCode::IM_A_TEAPOT,
        message: "boom".to_owned(),
    }));
    let replayed = get_access_group_info(Some(&deployments_failed), "alpha")
        .await
        .expect_err("the rethrown failure");
    assert_eq!(replayed.status, StatusCode::IM_A_TEAPOT);
    assert_eq!(replayed.message, "boom");

    let budgets_failed =
        ScriptedDatabase::new(vec![tagged("d1", "model-a", &["alpha"])], Vec::new());
    budgets_failed.fail_budgets(Failure::Http(HttpFailure {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "budget read failed".to_owned(),
    }));
    let rethrown = get_access_group_info(Some(&budgets_failed), "alpha")
        .await
        .expect_err("the rethrown failure");
    assert_eq!(rethrown.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rethrown.message, "budget read failed");

    let runtime_failed = ScriptedDatabase::new(Vec::new(), Vec::new());
    runtime_failed.fail_deployments(Failure::Runtime("bad row".to_owned()));
    let wrapped = get_access_group_info(Some(&runtime_failed), "alpha")
        .await
        .expect_err("the wrapped failure");
    assert_eq!(wrapped.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(wrapped.message, "Failed to get access group info: bad row");
}

#[tokio::test]
async fn database_before_queries() {
    let missing_database = list_access_groups::<ScriptedDatabase>(None)
        .await
        .expect_err("the missing database");
    assert_eq!(missing_database.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(missing_database.message, "Database not connected.");

    let missing_info_database = get_access_group_info::<ScriptedDatabase>(None, "alpha")
        .await
        .expect_err("the missing database");
    assert_eq!(
        missing_info_database.status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(missing_info_database.message, "Database not connected.");
}

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use crate::model_group_data::errors::GroupDataError;
use crate::model_group_data::ports::{
    BudgetInclude, GroupBudgetCreate, GroupBudgetUpdate, GroupDatabase,
};
use crate::model_group_data::store::PostgresGroupData;
use crate::model_group_data::types::{DeploymentRow, GroupBudgetRow};

use super::support::{Failures, Operations, runtime};

// The real Postgres database, with the operation log and the failure queue the write-order, reload and exception cases pin.
pub(crate) struct RecordingDatabase<'db> {
    pub(crate) inner: PostgresGroupData<'db>,
    pub(crate) operations: Operations,
    // rows the first all-deployments read hides, so the existence pass can ignore a row the main write loop then trips on
    pub(crate) hidden: &'db BTreeSet<String>,
    pub(crate) reads: &'db AtomicUsize,
    pub(crate) all_read_failures: &'db Failures,
    pub(crate) write_failures: &'db Failures,
    pub(crate) budget_delete_failures: &'db Failures,
}

fn by_model_id(left: &DeploymentRow, right: &DeploymentRow) -> Ordering {
    left.model_id.cmp(&right.model_id)
}

impl RecordingDatabase<'_> {
    // The next queued read failure fires on any all-read; the first successful read answers discovery without the hidden rows.
    async fn all_deployments(&self) -> Result<Vec<DeploymentRow>, GroupDataError> {
        if let Some(message) = self.all_read_failures.pop() {
            return Err(runtime(message));
        }
        let first = self.reads.fetch_add(1, AtomicOrdering::SeqCst) == 0;
        let mut rows = GroupDatabase::deployment_find_many(&self.inner, None).await?;
        if first {
            rows.retain(|row| !self.hidden.contains(&row.model_id));
        }
        rows.sort_by(by_model_id);
        Ok(rows)
    }
}

impl GroupDatabase for RecordingDatabase<'_> {
    fn deployment_find_many(
        &self,
        model_names: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<DeploymentRow>, GroupDataError>> + Send {
        let recorded = model_names.map_or_else(
            || "deployments_read".to_owned(),
            |names| format!("deployments_read_names:{}", names.join(",")),
        );
        self.operations.record(recorded);
        async move {
            match model_names {
                None => self.all_deployments().await,
                Some(names) => {
                    let mut rows =
                        GroupDatabase::deployment_find_many(&self.inner, Some(names)).await?;
                    rows.sort_by(by_model_id);
                    Ok(rows)
                }
            }
        }
    }

    fn deployment_find_unique(
        &self,
        model_id: &str,
    ) -> impl Future<Output = Result<Option<DeploymentRow>, GroupDataError>> + Send {
        self.operations
            .record(format!("deployment_read:{model_id}"));
        GroupDatabase::deployment_find_unique(&self.inner, model_id)
    }

    fn update_model_info(
        &self,
        model_id: &str,
        model_info: &str,
    ) -> impl Future<Output = Result<(), GroupDataError>> + Send {
        self.operations
            .record(format!("deployment_write:{model_id}"));
        let failure = self.write_failures.pop();
        async move {
            if let Some(message) = failure {
                return Err(runtime(message));
            }
            GroupDatabase::update_model_info(&self.inner, model_id, model_info).await
        }
    }

    fn budget_find_unique(
        &self,
        access_group: &str,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        GroupDatabase::budget_find_unique(&self.inner, access_group, include)
    }

    fn budget_find_many(
        &self,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<Vec<GroupBudgetRow>, GroupDataError>> + Send {
        GroupDatabase::budget_find_many(&self.inner, include)
    }

    fn budget_upsert(
        &self,
        create: &GroupBudgetCreate,
        update: &GroupBudgetUpdate,
        include: BudgetInclude,
    ) -> impl Future<Output = Result<GroupBudgetRow, GroupDataError>> + Send {
        GroupDatabase::budget_upsert(&self.inner, create, update, include)
    }

    fn budget_delete(
        &self,
        access_group: &str,
    ) -> impl Future<Output = Result<Option<GroupBudgetRow>, GroupDataError>> + Send {
        self.operations
            .record(format!("budget_delete:{access_group}"));
        let failure = self.budget_delete_failures.pop();
        async move {
            if let Some(message) = failure {
                return Err(runtime(message));
            }
            GroupDatabase::budget_delete(&self.inner, access_group).await
        }
    }
}

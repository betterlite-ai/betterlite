use std::sync::Arc;

use betterlite_db::policy_persistence::postgres_tables::PostgresTableError;
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicyTable, PolicyTableSource, PolicyVersionJson,
    PolicyVersionSourceRow, PolicyVersionTableSource,
};

use super::PolicyPersistence;

#[derive(Clone)]
pub(super) struct VersionClient(pub(super) Arc<PolicyPersistence>);

impl PolicyTableSource for VersionClient {
    type Table = PolicyPersistence;

    fn policy_table(&self) -> Self::Table {
        self.0.policy_table()
    }
}

impl PolicyVersionTableSource for VersionClient {
    type Table = Self;

    fn policy_version_source_table(&self) -> Self {
        self.clone()
    }
}

// The version service also accepts Prisma JSON strings. Postgres has already decoded both columns.
pub(super) fn source(row: PolicyRow) -> PolicyVersionSourceRow {
    PolicyVersionSourceRow {
        policy_id: row.policy_id,
        policy_name: row.policy_name,
        version_number: row.version_number.unwrap_or(1),
        inherit: row.inherit,
        description: row.description,
        guardrails_add: row.guardrails_add,
        guardrails_remove: row.guardrails_remove,
        condition: row.condition.map(PolicyVersionJson::Object),
        pipeline: row.pipeline.map(PolicyVersionJson::Object),
    }
}

impl PolicyTable<PolicyVersionSourceRow> for VersionClient {
    type Failure = PostgresTableError;

    async fn create(&self, data: PolicyClause) -> Result<PolicyVersionSourceRow, Self::Failure> {
        PolicyTable::<PolicyRow>::create(self.0.as_ref(), data)
            .await
            .map(source)
    }

    async fn find_unique(
        &self,
        filter: PolicyClause,
    ) -> Result<Option<PolicyVersionSourceRow>, Self::Failure> {
        let row = PolicyTable::<PolicyRow>::find_unique(self.0.as_ref(), filter).await?;
        Ok(row.map(source))
    }

    async fn find_many(
        &self,
        filter: Option<PolicyClause>,
        order: Option<PolicyOrder>,
    ) -> Result<Vec<PolicyVersionSourceRow>, Self::Failure> {
        let rows = PolicyTable::<PolicyRow>::find_many(self.0.as_ref(), filter, order).await?;
        Ok(rows.into_iter().map(source).collect())
    }

    async fn update(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> Result<PolicyVersionSourceRow, Self::Failure> {
        PolicyTable::<PolicyRow>::update(self.0.as_ref(), filter, data)
            .await
            .map(source)
    }

    async fn update_many(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> Result<usize, Self::Failure> {
        PolicyTable::<PolicyRow>::update_many(self.0.as_ref(), filter, data).await
    }

    async fn delete(
        &self,
        filter: PolicyClause,
    ) -> Result<Option<PolicyVersionSourceRow>, Self::Failure> {
        let row = PolicyTable::<PolicyRow>::delete(self.0.as_ref(), filter).await?;
        Ok(row.map(source))
    }

    async fn delete_many(&self, filter: PolicyClause) -> Result<usize, Self::Failure> {
        PolicyTable::<PolicyRow>::delete_many(self.0.as_ref(), filter).await
    }
}

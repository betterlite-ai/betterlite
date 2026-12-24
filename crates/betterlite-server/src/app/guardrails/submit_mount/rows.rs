use std::sync::Arc;

use betterlite_server_guardrails::guardrails::submissions::postgres_rows::PostgresSubmissionRows;
use betterlite_server_guardrails::guardrails::submissions::rows::{
    NewSubmission, SubmissionRow, SubmissionRows, SubmissionRowsError, TeamFilter,
};

use crate::app::guardrails::routes::database::Database;

// The Postgres rows borrow Prisma, so each call borrows it from the one handle the mutations share.
impl SubmissionRows for Database {
    async fn find_by_id(
        &self,
        guardrail_id: &str,
    ) -> Result<Option<SubmissionRow>, SubmissionRowsError> {
        let rows = PostgresSubmissionRows {
            client: Some(self.prisma()),
            publish: Arc::clone(&self.publish),
        };
        rows.find_by_id(guardrail_id).await
    }

    async fn find_by_name(
        &self,
        guardrail_name: &str,
    ) -> Result<Option<SubmissionRow>, SubmissionRowsError> {
        let rows = PostgresSubmissionRows {
            client: Some(self.prisma()),
            publish: Arc::clone(&self.publish),
        };
        rows.find_by_name(guardrail_name).await
    }

    async fn find_team_rows(
        &self,
        filter: TeamFilter,
    ) -> Result<Vec<SubmissionRow>, SubmissionRowsError> {
        let rows = PostgresSubmissionRows {
            client: Some(self.prisma()),
            publish: Arc::clone(&self.publish),
        };
        rows.find_team_rows(filter).await
    }

    async fn create(
        &self,
        submission: NewSubmission,
    ) -> Result<SubmissionRow, SubmissionRowsError> {
        let rows = PostgresSubmissionRows {
            client: Some(self.prisma()),
            publish: Arc::clone(&self.publish),
        };
        rows.create(submission).await
    }
}

use std::convert::Infallible;
use std::sync::Arc;

use rust_decimal::Decimal;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::{
    DailyDeploymentUsage, DateUsage, Deployment, DeploymentUsage, ModelUsageReadError,
    ModelUsageReads, TaskUsage, UsageReadFuture, UsageSums, UsageWindow,
};
use crate::postgres_store::errors::backend;
use crate::postgres_store::session::PostgresStore;

const DEPLOYMENT_SQL: &str = r#"SELECT model_group, model, custom_llm_provider, COALESCE(SUM(spend), 0)::double precision AS spend, COALESCE(SUM(prompt_tokens), 0)::bigint AS prompt_tokens, COALESCE(SUM(completion_tokens), 0)::bigint AS completion_tokens, COALESCE(SUM(request_count), 0)::bigint AS request_count, COALESCE(SUM(successful_requests), 0)::bigint AS successful_requests, COALESCE(SUM(failed_requests), 0)::bigint AS failed_requests FROM "LiteLLM_DailyModelUsage" WHERE date >= $1 AND date <= $2 GROUP BY model_group, model, custom_llm_provider ORDER BY model_group, model, custom_llm_provider"#;

const DAILY_SQL: &str = r#"SELECT date, model_group, model, custom_llm_provider, COALESCE(SUM(spend), 0)::double precision AS spend, COALESCE(SUM(prompt_tokens), 0)::bigint AS prompt_tokens, COALESCE(SUM(completion_tokens), 0)::bigint AS completion_tokens, COALESCE(SUM(request_count), 0)::bigint AS request_count, COALESCE(SUM(successful_requests), 0)::bigint AS successful_requests, COALESCE(SUM(failed_requests), 0)::bigint AS failed_requests FROM "LiteLLM_DailyModelUsage" WHERE date >= $1 AND date <= $2 AND (model_group, model, custom_llm_provider) IN (SELECT * FROM unnest($3::text[], $4::text[], $5::text[])) GROUP BY date, model_group, model, custom_llm_provider ORDER BY date ASC, model_group, model, custom_llm_provider"#;

const DATE_SQL: &str = r#"SELECT date, COALESCE(SUM(spend), 0)::double precision AS spend, COALESCE(SUM(prompt_tokens), 0)::bigint AS prompt_tokens, COALESCE(SUM(completion_tokens), 0)::bigint AS completion_tokens, COALESCE(SUM(request_count), 0)::bigint AS request_count, COALESCE(SUM(successful_requests), 0)::bigint AS successful_requests, COALESCE(SUM(failed_requests), 0)::bigint AS failed_requests FROM "LiteLLM_DailyModelUsage" WHERE date >= $1 AND date <= $2 GROUP BY date ORDER BY date ASC"#;

const TASK_SQL: &str = r#"SELECT task_type, model_group, model, custom_llm_provider, COALESCE(SUM(spend), 0)::double precision AS spend, COALESCE(SUM(prompt_tokens), 0)::bigint AS prompt_tokens, COALESCE(SUM(completion_tokens), 0)::bigint AS completion_tokens, COALESCE(SUM(request_count), 0)::bigint AS request_count, COALESCE(SUM(successful_requests), 0)::bigint AS successful_requests, COALESCE(SUM(failed_requests), 0)::bigint AS failed_requests FROM "LiteLLM_DailyModelUsage" WHERE date >= $1 AND date <= $2 GROUP BY task_type, model_group, model, custom_llm_provider ORDER BY task_type, model_group, model, custom_llm_provider"#;

type Parameter<'parameter> = &'parameter (dyn ToSql + Sync);
type Decode<Out> = fn(&Row) -> Result<Out, ModelUsageReadError>;

macro_rules! column {
    ($row:expr, $name:expr) => {
        $row.try_get($name).map_err(backend::<Infallible>)?
    };
}

pub struct PostgresModelUsageReads {
    pub store: Arc<PostgresStore>,
}

impl PostgresModelUsageReads {
    // every read takes the window as $1 and $2, and the daily read its three arrays after them
    async fn read<Out>(
        &self,
        sql: &str,
        window: &UsageWindow,
        arrays: &[Parameter<'_>],
        decode: Decode<Out>,
    ) -> Result<Vec<Out>, ModelUsageReadError> {
        let bounds: [Parameter<'_>; 2] = [&window.start, &window.end];
        let parameters = [bounds.as_slice(), arrays].concat();
        let client = self.store.session().await?;
        let rows = client
            .query(sql, &parameters)
            .await
            .map_err(|driver| ModelUsageReadError::Database(backend(driver)))?;
        rows.iter().map(decode).collect()
    }

    // the daily read filters on the whole triple, so the three columns travel as parallel arrays
    async fn daily(
        &self,
        window: &UsageWindow,
        deployments: &[Deployment],
    ) -> Result<Vec<DailyDeploymentUsage>, ModelUsageReadError> {
        let groups: Vec<&str> = deployments
            .iter()
            .map(|deployment| deployment.model_group.as_str())
            .collect();
        let models: Vec<&str> = deployments
            .iter()
            .map(|deployment| deployment.model.as_str())
            .collect();
        let providers: Vec<&str> = deployments
            .iter()
            .map(|deployment| deployment.custom_llm_provider.as_str())
            .collect();
        self.read(
            DAILY_SQL,
            window,
            &[&groups, &models, &providers],
            daily_usage,
        )
        .await
    }
}

impl ModelUsageReads for PostgresModelUsageReads {
    fn by_deployment<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<DeploymentUsage>> {
        Box::pin(self.read(DEPLOYMENT_SQL, window, &[], deployment_usage))
    }

    fn daily_by_deployment<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
        deployments: &'reads [Deployment],
    ) -> UsageReadFuture<'reads, Vec<DailyDeploymentUsage>> {
        Box::pin(self.daily(window, deployments))
    }

    fn by_date<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<DateUsage>> {
        Box::pin(self.read(DATE_SQL, window, &[], date_usage))
    }

    fn by_task<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<TaskUsage>> {
        Box::pin(self.read(TASK_SQL, window, &[], task_usage))
    }
}

fn deployment(row: &Row) -> Result<Deployment, ModelUsageReadError> {
    Ok(Deployment {
        model_group: column!(row, "model_group"),
        model: column!(row, "model"),
        custom_llm_provider: column!(row, "custom_llm_provider"),
    })
}

fn deployment_usage(row: &Row) -> Result<DeploymentUsage, ModelUsageReadError> {
    Ok(DeploymentUsage {
        deployment: deployment(row)?,
        sums: usage_sums(row)?,
    })
}

fn daily_usage(row: &Row) -> Result<DailyDeploymentUsage, ModelUsageReadError> {
    Ok(DailyDeploymentUsage {
        date: column!(row, "date"),
        usage: deployment_usage(row)?,
    })
}

fn date_usage(row: &Row) -> Result<DateUsage, ModelUsageReadError> {
    Ok(DateUsage {
        date: column!(row, "date"),
        sums: usage_sums(row)?,
    })
}

fn task_usage(row: &Row) -> Result<TaskUsage, ModelUsageReadError> {
    Ok(TaskUsage {
        task_type: column!(row, "task_type"),
        usage: deployment_usage(row)?,
    })
}

// spend is a double precision column; from_f64_retain keeps the float Prisma returns whole instead of rounding it to its shortest digits, so the sum prints back as the same float and two distinct sums never rank as a tie
fn usage_sums(row: &Row) -> Result<UsageSums, ModelUsageReadError> {
    let spend: f64 = column!(row, "spend");
    Ok(UsageSums {
        spend: Decimal::from_f64_retain(spend).ok_or(ModelUsageReadError::NonFiniteSpend)?,
        prompt_tokens: column!(row, "prompt_tokens"),
        completion_tokens: column!(row, "completion_tokens"),
        request_count: column!(row, "request_count"),
        successful_requests: column!(row, "successful_requests"),
        failed_requests: column!(row, "failed_requests"),
    })
}

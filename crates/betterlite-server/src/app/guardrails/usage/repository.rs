use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_db::auxiliary_repository::bindings::{
    DailyGuardrailMetrics, DailyGuardrailUsageUnits, DailyPolicyMetrics, GuardrailsTable,
    PolicyTable,
};
use betterlite_db::auxiliary_repository::repository::{PrismaTableRepository, TableBinding};
use betterlite_server_guardrails::guardrails::usage_projections::{
    records::{GuardrailRecord, PolicyRecord, UsageGuardrailParams, UsageMetricRow},
    window::UsageWindow,
};
use chrono::{Days, NaiveDate};
use deadpool_postgres::Client;
use tokio_postgres::{error::SqlState, types::Json};

use super::errors::UsageError;
use super::projections::{Catalog, Periods};
use super::{Dashboard, Database, Scope};

pub(super) async fn reader<T>(db: &Database, table: T) -> Result<Client, UsageError>
where
    T: TableBinding,
{
    let access =
        PrismaTableRepository::new(Some(db.stores.client()), Arc::clone(&db.publish), table)
            .access()?;
    access.read.session().await.map_err(UsageError::from)
}

fn configured(item: Guardrail) -> GuardrailRecord {
    let Guardrail {
        guardrail_id,
        guardrail_name,
        litellm_params,
        guardrail_info,
        ..
    } = item;
    GuardrailRecord {
        guardrail_id,
        guardrail_name: Some(guardrail_name),
        litellm_params: UsageGuardrailParams {
            guardrail: Some(litellm_params.guardrail),
        },
        guardrail_info,
    }
}

async fn guardrails(db: &Database, id: Option<&str>) -> Result<Vec<GuardrailRecord>, UsageError> {
    let client = reader(db, GuardrailsTable).await?;
    // The dashboard reads mappings only, even when the registry stored a JSON string.
    let sql = format!(
        r#"SELECT jsonb_build_object(
            'guardrail_id', guardrail_id,
            'guardrail_name', guardrail_name,
            'litellm_params', jsonb_build_object('guardrail', litellm_params->>'guardrail'),
            'guardrail_info', CASE WHEN jsonb_typeof(guardrail_info) = 'object'
                                   THEN guardrail_info END
        )
        FROM "{}" WHERE $1::text IS NULL OR guardrail_id=$1"#,
        GuardrailsTable::TABLE
    );
    let rows = client.query(&sql, &[&id]).await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let Json(record) = row.try_get(0)?;
        records.push(record);
    }
    Ok(records)
}

impl Dashboard {
    pub(super) async fn lookup(
        &self,
        db: &Database,
        id: &str,
    ) -> Result<Option<GuardrailRecord>, UsageError> {
        if let Some(record) = guardrails(db, Some(id)).await?.pop() {
            return Ok(Some(record));
        }
        let handler = self.runtime.handler().read().await;
        Ok(handler
            .get_config_guardrail_by_id(id)
            .cloned()
            .map(configured))
    }

    pub(super) async fn catalog(&self, db: &Database, scope: Scope) -> Result<Catalog, UsageError> {
        if matches!(scope, Scope::Policies) {
            let client = reader(db, PolicyTable).await?;
            let sql = format!(
                r#"SELECT policy_id,policy_name FROM "{}""#,
                PolicyTable::TABLE
            );
            let mut rows = Vec::new();
            for row in client.query(&sql, &[]).await? {
                rows.push(PolicyRecord {
                    policy_id: row.try_get(0)?,
                    policy_name: row.try_get(1)?,
                });
            }
            return Ok(Catalog::Policies(rows));
        }
        let mut rows = guardrails(db, None).await?;
        let seen: BTreeSet<_> = rows
            .iter()
            .filter_map(|row| row.guardrail_id.clone())
            .collect();
        let config = self.runtime.handler().read().await.list_config_guardrails();
        rows.extend(
            config
                .into_iter()
                .filter(|item| {
                    item.guardrail_id
                        .as_ref()
                        .is_none_or(|id| !seen.contains(id))
                })
                .map(configured),
        );
        Ok(Catalog::Guardrails(rows))
    }
}

pub(super) async fn periods(
    db: &Database,
    scope: Scope,
    window: &UsageWindow,
    ids: &[&str],
) -> Result<Periods, UsageError> {
    let (client, table, key) = match scope {
        Scope::Guardrails => (
            reader(db, DailyGuardrailMetrics).await?,
            DailyGuardrailMetrics::TABLE,
            "guardrail_id",
        ),
        Scope::Policies => (
            reader(db, DailyPolicyMetrics).await?,
            DailyPolicyMetrics::TABLE,
            "policy_id",
        ),
    };
    let mut result = metrics(&client, table, key, window, ids).await?;
    drop(client);
    if matches!(scope, Scope::Guardrails) {
        units(db, window, ids, &mut result).await?;
    }
    Ok(result)
}

async fn metrics(
    client: &Client,
    table: &'static str,
    key: &'static str,
    window: &UsageWindow,
    ids: &[&str],
) -> Result<Periods, UsageError> {
    let start = NaiveDate::parse_from_str(&window.start, "%Y-%m-%d")?;
    let previous = start
        .checked_sub_days(Days::new(7))
        .unwrap_or(NaiveDate::MIN)
        .to_string();
    let sql = format!(
        r#"SELECT {key}, date, requests_evaluated, passed_count, blocked_count, flagged_count
        FROM "{table}" WHERE date BETWEEN $1 AND $2 AND (cardinality($3::text[])=0 OR {key}=ANY($3))"#
    );
    let mut result = Periods::default();
    for row in client.query(&sql, &[&previous, &window.end, &ids]).await? {
        let metric = UsageMetricRow {
            id: row.try_get(0)?,
            date: row.try_get(1)?,
            requests_evaluated: row.try_get(2)?,
            passed_count: row.try_get(3)?,
            blocked_count: row.try_get(4)?,
            flagged_count: row.try_get(5)?,
        };
        if metric.date < window.start {
            result.previous.push(metric);
        } else {
            result.current.push(metric);
        }
    }
    Ok(result)
}

async fn units(
    db: &Database,
    window: &UsageWindow,
    ids: &[&str],
    result: &mut Periods,
) -> Result<(), UsageError> {
    let client = reader(db, DailyGuardrailUsageUnits).await?;
    let sql = format!(
        r#"SELECT date,to_jsonb(counter) FROM "{}" AS counter
        WHERE date BETWEEN $1 AND $2 AND (cardinality($3::text[])=0 OR guardrail_id=ANY($3))"#,
        DailyGuardrailUsageUnits::TABLE
    );
    let rows = match client
        .query(&sql, &[&window.start, &window.end, &ids])
        .await
    {
        Err(error) if error.code() == Some(&SqlState::UNDEFINED_TABLE) => {
            tracing::warn!(
                "Guardrail usage units are unavailable until the LiteLLM_DailyGuardrailUsageUnits migration is applied: {error}"
            );
            return Ok(());
        }
        other => other?,
    };
    for row in rows {
        result.dates.push(row.try_get(0)?);
        result.units.push(row.try_get::<_, Json<_>>(1)?.0);
    }
    Ok(())
}

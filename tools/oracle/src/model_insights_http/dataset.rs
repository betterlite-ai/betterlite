use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Builder;
use tokio::task::JoinSet;
use tokio_postgres::{NoTls, SimpleQueryMessage, SimpleQueryRow};

use super::error::ModelInsightsHttpError;
use crate::runner::fixtures::FixtureGuard;

pub(crate) const DATASET: &str =
    include_str!("../../fixtures/model-insights/daily-model-usage.sql");

pub(crate) const HISTORY: &str =
    include_str!("../../fixtures/model-insights/prompt-caching-requests.sql");

const COLUMNS_SQL: &str = "SELECT column_name || ' ' || data_type || ' ' || is_nullable || coalesce(' ' || datetime_precision, '') FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'LiteLLM_DailyModelUsage' ORDER BY ordinal_position";

const COLUMNS: [&str; 13] = [
    "date text NO",
    "model_group text NO",
    "model text NO",
    "custom_llm_provider text NO",
    "task_type text NO",
    "spend double precision NO",
    "prompt_tokens bigint NO",
    "completion_tokens bigint NO",
    "request_count bigint NO",
    "successful_requests bigint NO",
    "failed_requests bigint NO",
    "created_at timestamp without time zone NO 3",
    "updated_at timestamp without time zone NO 3",
];

const KEY_SQL: &str = "SELECT column_name FROM information_schema.key_column_usage WHERE table_schema = current_schema() AND table_name = 'LiteLLM_DailyModelUsage' AND constraint_name = 'LiteLLM_DailyModelUsage_pkey' ORDER BY ordinal_position";

const PRIMARY_KEY: [&str; 5] = [
    "date",
    "model_group",
    "model",
    "custom_llm_provider",
    "task_type",
];

const ROWS_SQL: &str = "SELECT concat_ws('|', \"date\", model_group, model, custom_llm_provider, task_type, spend, prompt_tokens, completion_tokens, request_count, successful_requests, failed_requests, created_at, updated_at) FROM \"LiteLLM_DailyModelUsage\" ORDER BY \"date\", model_group, model, custom_llm_provider, task_type";

const HISTORY_ROWS_SQL: &str = "SELECT concat_ws('|', request_id, call_type, spend, \"startTime\", \"endTime\", model, model_id, model_group, custom_llm_provider, cache_hit, metadata) FROM \"LiteLLM_SpendLogs\" ORDER BY request_id";

const SENTINEL_SET: &str = "UPDATE \"LiteLLM_DailyModelUsage\" SET spend = 4321.5 WHERE \"date\" = '2026-01-10' AND model_group = 'gpt-4o' AND model = 'gpt-4o' AND custom_llm_provider = 'openai' AND task_type = 'classification'";

const SENTINEL_READ: &str = "SELECT spend::numeric::text FROM \"LiteLLM_DailyModelUsage\" WHERE \"date\" = '2026-01-10' AND model_group = 'gpt-4o' AND model = 'gpt-4o' AND custom_llm_provider = 'openai' AND task_type = 'classification'";

const SENTINEL_RESTORE: &str = "UPDATE \"LiteLLM_DailyModelUsage\" SET spend = 3.25 WHERE \"date\" = '2026-01-10' AND model_group = 'gpt-4o' AND model = 'gpt-4o' AND custom_llm_provider = 'openai' AND task_type = 'classification'";

// both peers get the same explicit rows, and the checks run before either gateway starts
pub(crate) fn prepare(guard: &FixtureGuard) -> Result<(), ModelInsightsHttpError> {
    let (first, second) = guard
        .databases
        .as_ref()
        .ok_or(ModelInsightsHttpError::NoDatabases)?;
    let litellm = &first.options.url;
    let betterlite = &second.options.url;
    for statements in [DATASET, HISTORY] {
        query(litellm, statements)?;
        query(betterlite, statements)?;
    }
    let columns: Vec<String> = query(litellm, COLUMNS_SQL)?.into_iter().flatten().collect();
    if columns != COLUMNS {
        return Err(ModelInsightsHttpError::Columns { found: columns });
    }
    let key: Vec<String> = query(litellm, KEY_SQL)?.into_iter().flatten().collect();
    if key != PRIMARY_KEY {
        return Err(ModelInsightsHttpError::PrimaryKey { found: key });
    }
    query(litellm, SENTINEL_SET)?;
    let changed = query(litellm, SENTINEL_READ)?;
    let untouched = query(betterlite, SENTINEL_READ)?;
    query(litellm, SENTINEL_RESTORE)?;
    if changed != [["4321.5"]] || untouched != [["3.25"]] {
        return Err(ModelInsightsHttpError::SentinelShared);
    }
    // compared after the restore, so the gateways start from the same rows
    for (table, rows) in [
        ("LiteLLM_DailyModelUsage", ROWS_SQL),
        ("LiteLLM_SpendLogs", HISTORY_ROWS_SQL),
    ] {
        if query(litellm, rows)? != query(betterlite, rows)? {
            return Err(ModelInsightsHttpError::RowsDiffer { table });
        }
    }
    Ok(())
}

pub(crate) fn query(
    url: &SecretString,
    sql: &str,
) -> Result<Vec<Vec<String>>, ModelInsightsHttpError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ModelInsightsHttpError::Runtime)?;
    runtime.block_on(text_rows(url, sql))
}

async fn text_rows(
    url: &SecretString,
    sql: &str,
) -> Result<Vec<Vec<String>>, ModelInsightsHttpError> {
    let (client, connection) = tokio_postgres::connect(url.expose_secret(), NoTls)
        .await
        .map_err(ModelInsightsHttpError::Postgres)?;
    let mut drivers = JoinSet::new();
    drivers.spawn(connection);
    let messages = client.simple_query(sql).await;
    // the connection task ends only once its client is gone
    drop(client);
    while let Some(joined) = drivers.join_next().await {
        joined
            .map_err(ModelInsightsHttpError::Join)?
            .map_err(ModelInsightsHttpError::Postgres)?;
    }
    let mut rows = Vec::new();
    for message in messages.map_err(ModelInsightsHttpError::Postgres)? {
        if let SimpleQueryMessage::Row(row) = message {
            rows.push(texts(&row)?);
        }
    }
    Ok(rows)
}

fn texts(row: &SimpleQueryRow) -> Result<Vec<String>, ModelInsightsHttpError> {
    let mut columns = Vec::with_capacity(row.len());
    for index in 0..row.len() {
        let text = row
            .try_get(index)
            .map_err(ModelInsightsHttpError::Postgres)?
            .ok_or(ModelInsightsHttpError::NullColumn { index })?;
        columns.push(text.to_owned());
    }
    Ok(columns)
}

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_postgres::types::ToSql;

use crate::tag_reads::error::TagReadError;
use crate::tag_reads::ports::TagReadStore;
use crate::tag_reads::records::{DynamicTagGroup, StoredTagRow};

// _tokens_db.find_many(where={"user_id": user_id}), narrowed to the token column the scope reads.
const USER_TOKENS_SQL: &str =
    "SELECT \"token\" FROM \"LiteLLM_VerificationToken\" WHERE \"user_id\" = $1";

// _tag_table.find_many(include={"litellm_budget_table": True}), the linked row nested under its relation name.
const STORED_TAGS_SQL: &str = "SELECT (to_jsonb(t) || CASE WHEN b.\"budget_id\" IS NULL THEN '{}'::jsonb ELSE jsonb_build_object('litellm_budget_table', to_jsonb(b)) END)::text FROM \"LiteLLM_TagTable\" AS t LEFT JOIN \"LiteLLM_BudgetTable\" AS b ON b.\"budget_id\" = t.\"budget_id\" WHERE ($1::text[] IS NULL OR t.\"tag_name\" = ANY($1))";

// _daily_tag_table.group_by(by=["tag"], where=..., min={"created_at": True}, max={"updated_at": True}).
const DYNAMIC_GROUPS_SQL: &str = "SELECT jsonb_build_object('tag', d.\"tag\", 'created_at', MIN(d.\"created_at\"), 'updated_at', MAX(d.\"updated_at\"))::text FROM \"LiteLLM_DailyTagSpend\" AS d WHERE d.\"tag\" IS NOT NULL AND ($1::text[] IS NULL OR d.\"api_key\" = ANY($1)) AND ($2::text IS NULL OR d.\"date\" >= $2) AND ($3::text IS NULL OR d.\"date\" <= $3) GROUP BY d.\"tag\"";

pub struct PostgresTagReadStore {
    store: Arc<PostgresStore>,
}

impl PostgresTagReadStore {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TagReadStore for PostgresTagReadStore {
    async fn user_tokens(&self, user_id: &str) -> Result<Vec<String>, TagReadError> {
        read_user_tokens(self.store.as_ref(), user_id).await
    }

    async fn stored_tags(
        &self,
        names: Option<&[String]>,
    ) -> Result<Vec<StoredTagRow>, TagReadError> {
        read_stored_tags(self.store.as_ref(), names).await
    }

    async fn dynamic_tag_groups(
        &self,
        api_keys: Option<&[String]>,
        start_date: Option<&str>,
        end_date: Option<&str>,
    ) -> Result<Vec<DynamicTagGroup>, TagReadError> {
        read_dynamic_tag_groups(self.store.as_ref(), api_keys, start_date, end_date).await
    }
}

async fn read_user_tokens(
    store: &PostgresStore,
    user_id: &str,
) -> Result<Vec<String>, TagReadError> {
    let session = store.session().await?;
    let rows = session
        .query(USER_TOKENS_SQL, &[&user_id])
        .await
        .map_err(|error| TagReadError::Database(backend(error)))?;
    let mut tokens = Vec::with_capacity(rows.len());
    for row in &rows {
        let token: Option<String> = row
            .try_get(0)
            .map_err(|error| TagReadError::Database(backend(error)))?;
        if let Some(stored) = token.filter(|value| !value.is_empty()) {
            tokens.push(stored);
        }
    }
    Ok(tokens)
}

async fn read_stored_tags(
    store: &PostgresStore,
    names: Option<&[String]>,
) -> Result<Vec<StoredTagRow>, TagReadError> {
    let session = store.session().await?;
    let filter = names.map(<[String]>::to_vec);
    let params: &[&(dyn ToSql + Sync)] = &[&filter];
    let rows = session
        .query(STORED_TAGS_SQL, params)
        .await
        .map_err(|error| TagReadError::Database(backend(error)))?;
    let mut tags = Vec::with_capacity(rows.len());
    for row in &rows {
        let text: String = row
            .try_get(0)
            .map_err(|error| TagReadError::Database(backend(error)))?;
        tags.push(serde_json::from_str::<StoredTagRow>(&text).map_err(TagReadError::Decode)?);
    }
    Ok(tags)
}

async fn read_dynamic_tag_groups(
    store: &PostgresStore,
    api_keys: Option<&[String]>,
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<Vec<DynamicTagGroup>, TagReadError> {
    let session = store.session().await?;
    let keys = api_keys.map(<[String]>::to_vec);
    let start = start_date.map(str::to_owned);
    let end = end_date.map(str::to_owned);
    let params: &[&(dyn ToSql + Sync)] = &[&keys, &start, &end];
    let rows = session
        .query(DYNAMIC_GROUPS_SQL, params)
        .await
        .map_err(|error| TagReadError::Database(backend(error)))?;
    let mut groups = Vec::with_capacity(rows.len());
    for row in &rows {
        let text: String = row
            .try_get(0)
            .map_err(|error| TagReadError::Database(backend(error)))?;
        groups.push(serde_json::from_str::<DynamicTagGroup>(&text).map_err(TagReadError::Decode)?);
    }
    Ok(groups)
}

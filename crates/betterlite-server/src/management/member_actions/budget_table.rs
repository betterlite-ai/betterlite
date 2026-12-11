use super::transaction::Transaction;
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_spend::member_budget_patch::{
    error::MemberBudgetError,
    ports::{BudgetTable as BudgetPort, BudgetWriteTx},
    record::BudgetRecord,
};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::io;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

pub(super) struct BudgetTable<'tx>(pub &'tx Transaction);

impl BudgetTable<'_> {
    async fn rows<T>(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<T>, MemberBudgetError>
    where
        T: DeserializeOwned,
    {
        let rows = self.0.query(sql, parameters).await.map_err(|error| {
            MemberBudgetError::Decode(serde_json::Error::io(io::Error::other(error)))
        })?;
        rows.iter()
            .map(|row| {
                let text: String = row.try_get(0).map_err(MemberBudgetError::Query)?;
                serde_json::from_str(&text).map_err(MemberBudgetError::Decode)
            })
            .collect()
    }

    async fn link(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<(), MemberBudgetError> {
        let rows: Vec<String> = match budget_id {
            Some(id) => self.rows(r#"INSERT INTO "LiteLLM_TeamMembership" (user_id,team_id,budget_id) VALUES ($1,$2,$3) ON CONFLICT (user_id,team_id) DO UPDATE SET budget_id=EXCLUDED.budget_id RETURNING to_json(user_id)::text"#, &[&user_id, &team_id, &id]).await?,
            None => self.rows(r#"UPDATE "LiteLLM_TeamMembership" SET budget_id=NULL WHERE user_id=$1 AND team_id=$2 RETURNING to_json(user_id)::text"#, &[&user_id, &team_id]).await?,
        };
        rows.first().ok_or(MemberBudgetError::MissingRow)?;
        Ok(())
    }
}

#[async_trait]
impl BudgetPort for BudgetTable<'_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        self.rows(
            r#"SELECT row_to_json(b)::text FROM "LiteLLM_BudgetTable" b WHERE budget_id=$1"#,
            &[&budget_id],
        )
        .await
        .map(|mut rows| rows.pop())
    }

    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        let text = serde_json::to_string(&data).map_err(MemberBudgetError::Encode)?;
        let id = Uuid::new_v4().to_string();
        self.rows(r#"INSERT INTO "LiteLLM_BudgetTable" SELECT r.* FROM jsonb_populate_record(NULL::"LiteLLM_BudgetTable", '{"allowed_models":[]}'::jsonb || jsonb_build_object('budget_id',$2::text,'created_at',now(),'updated_at',now()) || $1::text::jsonb) r RETURNING row_to_json("LiteLLM_BudgetTable")::text"#, &[&text, &id]).await?.pop().ok_or(MemberBudgetError::MissingRow)
    }

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        let text = serde_json::to_string(&data).map_err(MemberBudgetError::Encode)?;
        let rows: Vec<BudgetRecord> = self.rows(r#"UPDATE "LiteLLM_BudgetTable" b SET (max_budget,soft_budget,max_parallel_requests,tpm_limit,rpm_limit,tpd_limit,model_max_budget,budget_duration,budget_reset_at,allowed_models,temp_budget_increase,temp_budget_expiry,updated_by,updated_at) = (SELECT r.max_budget,r.soft_budget,r.max_parallel_requests,r.tpm_limit,r.rpm_limit,r.tpd_limit,r.model_max_budget,r.budget_duration,r.budget_reset_at,r.allowed_models,r.temp_budget_increase,r.temp_budget_expiry,r.updated_by,now() FROM jsonb_populate_record(b,$1::text::jsonb) r) WHERE b.budget_id=$2 RETURNING row_to_json(b)::text"#, &[&text, &budget_id]).await?;
        rows.first().ok_or(MemberBudgetError::MissingRow)?;
        Ok(())
    }
}

#[async_trait]
impl BudgetWriteTx for BudgetTable<'_> {
    async fn disconnect_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.link(user_id, team_id, None).await
    }

    async fn connect_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberBudgetError> {
        self.link(user_id, team_id, Some(budget_id)).await
    }
}

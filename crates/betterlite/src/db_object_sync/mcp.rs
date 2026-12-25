use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::mcp_stored_contracts::{JsonValue, MCPAuth};
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::server_record::OAuth2Flow;
use betterlite_server_mcp::mcp::backfills::flow::backfill_null_oauth2_flows;
use betterlite_server_mcp::mcp::backfills::issuer::heal_stamped_issuers;
use betterlite_server_mcp::mcp::backfills::log::TracingBackfillLog;
use betterlite_server_mcp::mcp::backfills::{
    DISCOVERY_ACTOR, FLOW_BACKFILL_ACTOR, FlowBackfillTable, FlowCandidateRow,
    ISSUER_STAMP_BACKFILL_ACTOR, IssuerBackfillTable, IssuerCandidateRow, UserCredentialRow,
    flow_name,
};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use tokio_postgres::types::Json;

use super::ports::{DbObjectStoreError, McpSync};

pub struct McpDatabase {
    pub registry: Arc<McpRegistry>,
    // Both passes must read the writer so the issuer check sees the flow pass's audit actor.
    pub store: Arc<PostgresStore>,
}

#[async_trait]
impl McpSync for McpDatabase {
    fn registry(&self) -> &Arc<McpRegistry> {
        &self.registry
    }

    async fn backfill_flows(&self) -> Result<(), DbObjectStoreError> {
        backfill_null_oauth2_flows(self, &self.registry.parts.cipher, &TracingBackfillLog)
            .await
            .map_err(|source| DbObjectStoreError {
                source: Box::new(source),
            })?;
        Ok(())
    }

    async fn heal_issuers(&self) -> Result<(), DbObjectStoreError> {
        heal_stamped_issuers(self, &TracingBackfillLog)
            .await
            .map_err(|source| DbObjectStoreError {
                source: Box::new(source),
            })?;
        Ok(())
    }
}

const NULL_FLOWS: &str = r#"SELECT server_id, authorization_url, registration_url, token_url, credentials
    FROM "LiteLLM_MCPServerTable" WHERE auth_type = 'oauth2' AND oauth2_flow IS NULL"#;
const CREDENTIALS: &str = r#"SELECT server_id, credential_b64 FROM "LiteLLM_MCPUserCredentials"
    WHERE server_id = ANY($1)"#;
const STAMP: &str = r#"UPDATE "LiteLLM_MCPServerTable"
    SET oauth2_flow = $2, updated_by = $3, updated_at = now()
    WHERE server_id = ANY($1) AND oauth2_flow IS NULL"#;

#[async_trait]
impl FlowBackfillTable for McpDatabase {
    type Error = DbError;

    async fn null_flow_rows(&self) -> Result<Vec<FlowCandidateRow>, DbError> {
        let session = self.store.session().await?;
        let rows = session.query(NULL_FLOWS, &[]).await.map_err(backend)?;
        rows.iter()
            .map(|row| {
                let credentials: Option<Json<JsonValue>> = row.try_get("credentials")?;
                Ok(FlowCandidateRow {
                    server_id: row.try_get("server_id")?,
                    authorization_url: row.try_get("authorization_url")?,
                    registration_url: row.try_get("registration_url")?,
                    token_url: row.try_get("token_url")?,
                    credentials: credentials.map(|value| value.0),
                })
            })
            .collect::<Result<_, _>>()
            .map_err(backend)
    }

    async fn user_credentials(
        &self,
        server_ids: &[String],
    ) -> Result<Vec<UserCredentialRow>, DbError> {
        let session = self.store.session().await?;
        let rows = session
            .query(CREDENTIALS, &[&server_ids])
            .await
            .map_err(backend)?;
        rows.iter()
            .map(|row| {
                Ok(UserCredentialRow {
                    server_id: row.try_get("server_id")?,
                    credential_b64: row.try_get("credential_b64")?,
                })
            })
            .collect::<Result<_, _>>()
            .map_err(backend)
    }

    async fn stamp_flow(&self, server_ids: &[String], flow: OAuth2Flow) -> Result<(), DbError> {
        let session = self.store.session().await?;
        session
            .execute(
                STAMP,
                &[&server_ids, &flow_name(flow), &FLOW_BACKFILL_ACTOR],
            )
            .await
            .map_err(backend)?;
        Ok(())
    }
}

const STAMPED: &str = r#"SELECT server_id, alias, server_name, to_jsonb(auth_type) AS auth_type,
    issuer, authorization_url, token_url, registration_url, updated_by
    FROM "LiteLLM_MCPServerTable" WHERE updated_by = $1
    AND auth_type IN ('oauth2', 'true_passthrough', 'oauth_delegate')"#;
const CLEAR: &str = r#"UPDATE "LiteLLM_MCPServerTable"
    SET issuer = NULL, updated_by = $2, updated_at = now()
    WHERE server_id = $1 AND updated_by = $3 RETURNING server_id"#;

#[async_trait]
impl IssuerBackfillTable for McpDatabase {
    type Error = DbError;

    async fn discovery_stamped_rows(&self) -> Result<Vec<IssuerCandidateRow>, DbError> {
        let session = self.store.session().await?;
        let rows = session
            .query(STAMPED, &[&DISCOVERY_ACTOR])
            .await
            .map_err(backend)?;
        rows.iter()
            .map(|row| {
                let Json(auth_type): Json<MCPAuth> = row.try_get("auth_type")?;
                Ok(IssuerCandidateRow {
                    server_id: row.try_get("server_id")?,
                    alias: row.try_get("alias")?,
                    server_name: row.try_get("server_name")?,
                    auth_type: Some(auth_type),
                    issuer: row.try_get("issuer")?,
                    authorization_url: row.try_get("authorization_url")?,
                    token_url: row.try_get("token_url")?,
                    registration_url: row.try_get("registration_url")?,
                    updated_by: row.try_get("updated_by")?,
                })
            })
            .collect::<Result<_, _>>()
            .map_err(backend)
    }

    async fn clear_issuer(&self, server_id: &str) -> Result<(), DbError> {
        let session = self.store.session().await?;
        // An administrator may have pinned a new issuer since the candidate read.
        session
            .query_one(
                CLEAR,
                &[&server_id, &ISSUER_STAMP_BACKFILL_ACTOR, &DISCOVERY_ACTOR],
            )
            .await
            .map_err(backend)?;
        Ok(())
    }
}

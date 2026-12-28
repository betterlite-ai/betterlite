use std::sync::{Arc, Mutex};

use betterlite_auth::agent_policy::{AgentResponse, PolicyFlag};
use betterlite_db::auxiliary_repository::bindings::PromptTable;
use betterlite_db::auxiliary_repository::repository::{
    PrismaTableRepository, TableBinding as _, TableError,
};
use betterlite_db::policy_persistence::attachment_sync::sync_attachments_from_db as sync_attachments;
use betterlite_db::policy_persistence::error::PersistenceError;
use betterlite_db::policy_persistence::policy_sync::sync_policies_from_db as sync_policies;
use betterlite_db::policy_persistence::postgres_tables::{
    PostgresPolicyTables, PostgresTableError,
};
use betterlite_db::policy_persistence::{AttachmentStore, PolicyStore};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::search_tools::convert::tool::SearchTool;
use betterlite_db::search_tools::error::SearchToolsError;
use betterlite_db::search_tools::registry::SearchToolRegistry;
use betterlite_db::search_tools::table_client::postgres::PostgresSearchTools;
use betterlite_db::tool_policy_store::deadline::{StatementBounds, TlsCanceller};
use betterlite_db::tool_policy_store::errors::ToolPolicyStoreError;
use betterlite_db::tool_policy_store::refresh::{
    ToolPolicyStore, sync_tool_policy_from_db as refresh_tool_policy,
};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::poll::poll_database;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRow;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::agent_credentials::error::AgentCredentialsError;
use betterlite_server_mcp::agent_credentials::kill_switch::serialize_agent_kill_switch;
use betterlite_server_mcp::agent_rows::listing::{
    AgentListError, get_all_agents_from_db as list_agents_from_db,
};
use betterlite_server_ops::tool_policy_routes::state::STATEMENT_DEADLINE;
use chrono::Utc;
use serde_json::{from_str, to_string};
use tokio_postgres::NoTls;

use crate::db_object_sync::ports::DbObjectStoreError;
use crate::deployment_sync::ports::DatabaseHandle;

mod prompt_rows;
pub mod vector_rows;
use prompt_rows::{PROMPTS_SQL, StoredPromptRow, decode_prompt_json};

#[derive(Clone, Copy)]
enum RegistrySync<'registry> {
    Policies(&'registry Mutex<PolicyRegistry>),
    Attachments(&'registry Mutex<AttachmentRegistry>),
}

pub struct DatabaseObjectRows {
    database: DatabaseHandle,
    guardrails: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    policies: Arc<Mutex<PolicyRegistry>>,
    attachments: Arc<Mutex<AttachmentRegistry>>,
    tool_policies: Arc<Mutex<ToolPolicyRegistry>>,
}

impl DatabaseObjectRows {
    #[must_use]
    pub const fn new(
        database: DatabaseHandle,
        guardrails: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
        policies: Arc<Mutex<PolicyRegistry>>,
        attachments: Arc<Mutex<AttachmentRegistry>>,
        tool_policies: Arc<Mutex<ToolPolicyRegistry>>,
    ) -> Self {
        Self {
            database,
            guardrails,
            policies,
            attachments,
            tool_policies,
        }
    }

    // ast-grep-ignore: no-one-line-functions - This fixed name and signature implement DbObjectStore.
    pub async fn sync_guardrails_from_db(&self) {
        poll_database(self.guardrails.as_ref()).await;
    }

    async fn sync_registry(&self, target: RegistrySync<'_>) -> Result<(), DbObjectStoreError> {
        let tables = PostgresPolicyTables {
            client: Some(self.database.client()),
            publish: redis_config_change_publisher(None),
        };
        match target {
            RegistrySync::Policies(registry) => {
                let store = PolicyStore {
                    client: &tables,
                    registry,
                    now: Utc::now,
                };
                sync_policies(&store)
                    .await
                    .map_err(DbObjectStoreError::from)
            }
            RegistrySync::Attachments(registry) => {
                let store = AttachmentStore {
                    client: &tables,
                    registry,
                    now: Utc::now,
                };
                sync_attachments(&store)
                    .await
                    .map_err(DbObjectStoreError::from)
            }
        }
    }

    pub async fn sync_policies_from_db(&self) -> Result<(), DbObjectStoreError> {
        self.sync_registry(RegistrySync::Policies(self.policies.as_ref()))
            .await
    }

    pub async fn sync_attachments_from_db(&self) -> Result<(), DbObjectStoreError> {
        self.sync_registry(RegistrySync::Attachments(self.attachments.as_ref()))
            .await
    }

    pub async fn get_all_agents_from_db(&self) -> Result<Vec<AgentResponse>, DbObjectStoreError> {
        list_agents_from_db(self.database.store.as_ref())
            .await?
            .into_iter()
            .map(|agent| -> Result<AgentResponse, DbObjectStoreError> {
                let switch_json = serialize_agent_kill_switch(agent.kill_switch.as_ref(), None)?;
                Ok(AgentResponse {
                    identity: from_str(&to_string(&agent.identity)?)?,
                    identity_managed: agent.identity_managed,
                    enabled: PolicyFlag(agent.enabled.0),
                    execution_mode: from_str(&to_string(&agent.execution_mode)?)?,
                    jwt_auth_configured: agent.jwt_auth_configured,
                    agent_id: agent.agent_id,
                    agent_name: agent.agent_name,
                    litellm_params: from_str(&to_string(&agent.litellm_params)?)?,
                    agent_card_params: from_str(&to_string(&agent.agent_card_params)?)?,
                    object_permission: from_str(&to_string(&agent.object_permission)?)?,
                    spend: agent.spend,
                    tpm_limit: agent.tpm_limit,
                    rpm_limit: agent.rpm_limit,
                    session_tpm_limit: agent.session_tpm_limit,
                    session_rpm_limit: agent.session_rpm_limit,
                    static_headers: agent.static_headers,
                    extra_headers: agent.extra_headers,
                    access_group_ids: agent.access_group_ids,
                    kill_switch: from_str(&switch_json)?,
                    keys: from_str(&to_string(&agent.keys)?)?,
                    search_score: agent.search_score,
                    created_at: from_str(&to_string(&agent.created_at)?)?,
                    updated_at: from_str(&to_string(&agent.updated_at)?)?,
                    created_by: agent.created_by,
                    updated_by: agent.updated_by,
                })
            })
            .collect()
    }

    pub async fn get_all_prompts_from_db(&self) -> Result<Vec<PromptRow>, DbObjectStoreError> {
        let repository = PrismaTableRepository::new(
            Some(self.database.client()),
            redis_config_change_publisher(None),
            PromptTable,
        );
        let access = repository.access().map_err(TableError::Database)?;
        let client = access.read.session().await.map_err(TableError::Database)?;
        let sql = format!("{PROMPTS_SQL} \"{}\" AS t", PromptTable::TABLE);
        let rows = client
            .query(&sql, &[])
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        let mut prompts: Vec<PromptRow> = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row
                .try_get(0)
                .map_err(|source| TableError::Database(backend(source)))?;
            let stored: StoredPromptRow = from_str(&text).map_err(TableError::Row)?;
            let litellm_params =
                decode_prompt_json(stored.litellm_params).map_err(TableError::Row)?;
            let prompt_info = stored
                .prompt_info
                .map(decode_prompt_json)
                .transpose()
                .map_err(TableError::Row)?;
            prompts.push(PromptRow {
                id: stored.id,
                prompt_id: stored.prompt_id,
                version: stored.version,
                environment: stored.environment,
                created_by: stored.created_by,
                created_at: stored.created_at,
                updated_at: stored.updated_at,
                litellm_params,
                prompt_info,
            });
        }
        Ok(prompts)
    }

    pub async fn get_all_search_tools_from_db(
        &self,
    ) -> Result<Vec<SearchTool>, DbObjectStoreError> {
        let table = PostgresSearchTools::new(
            Some(self.database.client()),
            redis_config_change_publisher(None),
        );
        let mut reconnect = self.database.reconnect.as_ref().map(Arc::clone);
        SearchToolRegistry::get_all_search_tools_from_db(&table, reconnect.as_mut())
            .await
            .map_err(DbObjectStoreError::from)
    }

    pub async fn sync_tool_policy_from_db(&self) -> Result<(), DbObjectStoreError> {
        let canceller = TlsCanceller { tls: NoTls };
        let store = ToolPolicyStore {
            database: self.database.store.as_ref(),
            registry: self.tool_policies.as_ref(),
            bounds: StatementBounds {
                deadline: STATEMENT_DEADLINE,
                canceller: &canceller,
            },
        };
        let mut reconnect = self.database.reconnect.as_ref().map(Arc::clone);
        refresh_tool_policy(&store, reconnect.as_mut())
            .await
            .map_err(DbObjectStoreError::from)
    }
}

impl From<TableError> for DbObjectStoreError {
    fn from(source: TableError) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

impl From<PersistenceError<PostgresTableError>> for DbObjectStoreError {
    fn from(source: PersistenceError<PostgresTableError>) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

impl From<AgentListError> for DbObjectStoreError {
    fn from(source: AgentListError) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

impl From<AgentCredentialsError> for DbObjectStoreError {
    fn from(source: AgentCredentialsError) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

impl From<serde_json::Error> for DbObjectStoreError {
    fn from(source: serde_json::Error) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

impl From<SearchToolsError> for DbObjectStoreError {
    fn from(source: SearchToolsError) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

impl From<ToolPolicyStoreError> for DbObjectStoreError {
    fn from(source: ToolPolicyStoreError) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

mod tests;

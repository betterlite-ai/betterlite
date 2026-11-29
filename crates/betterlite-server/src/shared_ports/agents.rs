use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_auth::agent_policy::AgentKillSwitchConfig as PolicyKillSwitch;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_core::agents::json::AgentJson;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::rows::RowCodec as _;
use betterlite_db::postgres_store::session::PostgresStore;

use crate::agent_rows::AGENT_SELECT_SQL;
use crate::agent_rows::codec::{AgentRowCodec, StoredAgent};
use crate::proxy_config_state::state::ProxyConfigState;
use crate::proxy_config_state::supported_db_objects::should_load_db_object;
use crate::registry_read_through::resyncs::{AgentResync, AgentSync, DbObjects, ObjectType};
use crate::registry_read_through::{RegistryReadThrough, ResyncError};
use crate::shared_ports::error::AgentSyncError;

// _resync_agents: the registry first, then one row under the reconcile lock so two requests register it once
pub struct RegistryAgentSync {
    pub registry: Arc<AgentRegistry>,
    pub db: Option<PostgresStore>,
}

impl RegistryAgentSync {
    pub fn new(registry: Arc<AgentRegistry>, db: Option<PostgresStore>) -> Self {
        Self { registry, db }
    }

    fn is_cached(&self, key: &str) -> bool {
        self.registry.get_agent_by_id(key).is_some()
            || self.registry.get_agent_by_name(key).is_some()
    }

    // find_unique by agent_id, then by agent_name; the row includes the object permission and identity joins
    async fn load(&self, key: &str) -> Result<bool, AgentSyncError> {
        let Some(store) = self.db.as_ref() else {
            return Ok(false);
        };
        let client = store
            .session()
            .await
            .map_err(|source| AgentSyncError::Database { source })?;
        let by_id = format!("{AGENT_SELECT_SQL} WHERE a.agent_id = $1");
        let found =
            client
                .query_opt(&by_id, &[&key])
                .await
                .map_err(|source| AgentSyncError::Database {
                    source: backend(source),
                })?;
        let row = match found {
            Some(row) => Some(row),
            None => {
                let by_name = format!("{AGENT_SELECT_SQL} WHERE a.agent_name = $1");
                client
                    .query_opt(&by_name, &[&key])
                    .await
                    .map_err(|source| AgentSyncError::Database {
                        source: backend(source),
                    })?
            }
        };
        let Some(row) = row else {
            return Ok(false);
        };
        let Some(stored) = AgentRowCodec
            .decode(&row)
            .map_err(|source| AgentSyncError::Decode { source })?
        else {
            return Ok(false);
        };
        self.registry.register_agent(policy_agent(&stored)?);
        Ok(true)
    }
}

impl AgentSync for RegistryAgentSync {
    fn cached(&self, key: &str) -> impl Future<Output = bool> + Send {
        ready(self.is_cached(key))
    }

    async fn load_locked(&self, key: &str) -> Result<bool, ResyncError> {
        let _guard = self.registry.reconcile().await;
        if self.is_cached(key) {
            return Ok(true);
        }
        self.load(key).await.map_err(ResyncError::from)
    }
}

impl From<AgentSyncError> for ResyncError {
    fn from(error: AgentSyncError) -> Self {
        Self::Failed {
            message: error.to_string(),
        }
    }
}

// AgentResponse.model_validate(row.model_dump()): the core type is the row, the policy type is what the registry holds
fn policy_agent(stored: &StoredAgent) -> Result<PolicyAgent, AgentSyncError> {
    let mut document =
        serde_json::to_value(&stored.agent).map_err(|source| AgentSyncError::Convert { source })?;
    if let AgentJson::Object(fields) = &mut document {
        drop(fields.remove("kill_switch"));
    }
    let text =
        serde_json::to_string(&document).map_err(|source| AgentSyncError::Convert { source })?;
    let mut agent: PolicyAgent =
        serde_json::from_str(&text).map_err(|source| AgentSyncError::Convert { source })?;
    agent.kill_switch = policy_kill_switch(stored.kill_switch_column.as_ref());
    Ok(agent)
}

// the column the codec parsed into the core type, read again as the policy type that evaluates the switch
fn policy_kill_switch(value: Option<&AgentJson>) -> Option<PolicyKillSwitch> {
    let stored = value?;
    let document = match stored {
        AgentJson::Null => return None,
        AgentJson::String(text) => serde_json::from_str::<AgentJson>(text).ok()?,
        AgentJson::Bool(_) | AgentJson::Number(_) | AgentJson::Array(_) | AgentJson::Object(_) => {
            stored.clone()
        }
    };
    serde_json::from_value(document).ok()
}

// proxy_server.prisma_client is not None, store_model_in_db is true and should_load_db_object allows the kind
pub struct ProxyDbObjects {
    pub config: Arc<ProxyConfigState>,
    pub has_client: bool,
}

impl ProxyDbObjects {
    pub fn new(config: Arc<ProxyConfigState>, has_client: bool) -> Self {
        Self { config, has_client }
    }
}

impl DbObjects for ProxyDbObjects {
    fn has_client(&self) -> bool {
        self.has_client
    }

    fn store_model_in_db(&self) -> bool {
        self.config.store_model_in_db_enabled()
    }

    fn should_load(&self, object_type: ObjectType) -> bool {
        let name = match object_type {
            ObjectType::Models => "models",
            ObjectType::Guardrails => "guardrails",
            ObjectType::Agents => "agents",
        };
        should_load_db_object(&self.config.general_settings, name)
    }
}

pub struct SharedAgents {
    pub registry: Arc<AgentRegistry>,
    pub read_through: Arc<RegistryReadThrough<AgentResync<RegistryAgentSync, ProxyDbObjects>>>,
}

impl SharedAgents {
    pub fn new(
        registry: Arc<AgentRegistry>,
        db: Option<PostgresStore>,
        proxy_config: Arc<ProxyConfigState>,
    ) -> Self {
        let db_objects = ProxyDbObjects::new(proxy_config, db.is_some());
        let read_through = RegistryReadThrough::new(AgentResync {
            sync: RegistryAgentSync::new(Arc::clone(&registry), db),
            db: db_objects,
        });
        Self {
            registry,
            read_through: Arc::new(read_through),
        }
    }
}

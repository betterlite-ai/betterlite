use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources, TargetAgents};
use betterlite_auth::agent_access::resolver::AgentAccessResolver;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_admission::ports::ManagedAdmission;
use betterlite_auth::managed_admission::admit::admit_managed_actor;
use betterlite_auth::managed_admission::error::AdmissionError;
use betterlite_auth::managed_admission::invoke::prepare_agent_invocation;
use betterlite_auth::managed_admission::ports::{AdmissionStore, InvocationSources, ReadThrough};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_base::registry_read_through::{RegistryReadThrough, Resync};

mod tests;

// Admission must share the registry's miss cache and resync budget with other lookups.
pub struct SharedLookup<Resyncs: Resync>(pub Arc<RegistryReadThrough<Resyncs>>);

impl<Resyncs: Resync> ReadThrough for SharedLookup<Resyncs> {
    async fn attempt(&self, agent_id_or_name: &str) -> bool {
        self.0.attempt(agent_id_or_name).await
    }
}

// B8645's AgentServices hands over all four, so admission reads the process's one registry and resolver
pub struct AgentAdmission<Store, Read, Grants, Targets, Humans> {
    pub registry: Arc<AgentRegistry>,
    pub access: Arc<AgentAccessResolver<Grants, Targets, Humans>>,
    pub read_through: Read,
    // None exactly without a database pool, since B4781 answers its 503 policy_unavailable only then
    pub store: Option<Store>,
}

#[async_trait]
impl<Store, Read, Grants, Targets, Humans> ManagedAdmission
    for AgentAdmission<Store, Read, Grants, Targets, Humans>
where
    Store: AdmissionStore + Send,
    Read: ReadThrough + Send,
    Grants: GrantSources + Send,
    Targets: TargetAgents + Send,
    Humans: HumanSources + Send,
{
    async fn admit(&self, auth: &mut UserAPIKeyAuth) -> Result<(), AdmissionError> {
        admit_managed_actor(auth, self.store.as_ref(), &self.registry, &self.access).await
    }

    // billable is B855's reading of the original request method, so it passes through unchanged
    async fn prepare(
        &self,
        auth: &mut UserAPIKeyAuth,
        target_name: &str,
        billable: bool,
    ) -> Result<(), AdmissionError> {
        let sources = InvocationSources {
            store: self.store.as_ref(),
            read_through: &self.read_through,
        };
        prepare_agent_invocation(auth, target_name, billable, &sources, &self.access).await
    }
}

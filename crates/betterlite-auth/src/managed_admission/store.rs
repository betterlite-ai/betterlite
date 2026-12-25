use crate::agent_policy::AgentResponse;
use crate::agent_store::{AgentIdentityStore, agent, retired};
use crate::identity::AgentIdentityFailure;

use super::ports::AdmissionStore;

// B4773's reads already turn a database error into the policy_unavailable failure admission answers with
impl AdmissionStore for AgentIdentityStore {
    fn agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<AgentResponse>, AgentIdentityFailure>> + Send {
        agent::load(self, agent_id)
    }

    fn retired_agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<bool, AgentIdentityFailure>> + Send {
        retired::agent_is_retired(self, agent_id)
    }
}

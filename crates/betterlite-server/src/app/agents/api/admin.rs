use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_mcp::agent_endpoints::admin_actions::AgentAdminState;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    AgentRowLookup, DeliveringTrigger, KillSwitchAuditWriter,
};
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;

use super::config_writer::LiveConfigWriter;
use super::kill_switch_client::ProxiedKillSwitchClient;
use super::public_groups::PublicAgentGroups;
use crate::app::agents::services::AgentServices;
use crate::state::ServerState;

// B4786's ports, built once at mount over the proxy's database, registry, audit pipeline and live config
#[must_use]
pub fn admin_state(
    state: &ServerState,
    services: &AgentServices,
    groups: &PublicAgentGroups,
) -> AgentAdminState {
    let shared = &state.shared;
    let audit = &state.audit_sink.parts;
    let database = shared.db.as_ref().map(|store| -> Arc<dyn AgentRowLookup> {
        Arc::new(PgAgentReads {
            store: Some(Arc::clone(store)),
        })
    });
    let writer = LiveConfigWriter {
        config: Arc::clone(&shared.config_sync.live_config),
        // the LiteLLM_Config writer the settings routes save through, None exactly without a database
        database: shared
            .general_settings
            .state
            .database
            .as_ref()
            .map(|database| Arc::clone(&database.store)),
    };
    let sink: Arc<dyn KillSwitchAuditWriter> = Arc::<AuditEventSink>::clone(&audit.sink);
    AgentAdminState {
        database,
        registry: Arc::<AgentRegistry>::clone(&services.agents.registry),
        public_groups: Arc::new(groups.clone()),
        config: Arc::new(writer),
        kill_switch: Arc::new(DeliveringTrigger {
            client: ProxiedKillSwitchClient {
                http: shared.http.clone(),
            },
        }),
        audit: sink,
        clock: Arc::clone(&audit.clock),
        new_id: Arc::clone(&audit.new_id),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    }
}

#![cfg(test)]

use betterlite_auth::source_auth::{fixtures::admitted_subject, with_explicit_grants_only};
use betterlite_mcp::access::RegistryReads as _;
use betterlite_mcp::auth::object_permission_hydration::reads::ObjectPermissionReads as _;
use betterlite_mcp::ceilings::live::{AdmissionMarkReads as _, ExpansionReads};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_grants::RegistryGrantReads;
use betterlite_server_mcp::mcp::live_admission::{
    AdmissionGates as _, AdmissionRequest, GateFailure,
};
use bytes::Bytes;
use http::{HeaderMap, Method};
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{AgentOnly, OutsideRoster, RegistryExpansion, RosterPermissions};
use crate::app::agents::services::AgentServices;
use crate::app::agents::services::tests::{Groups, caller_reads};
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn agent_scope_cannot_admit_an_mcp_request() {
    let request = AdmissionRequest {
        route: String::from("/mcp"),
        method: Method::POST,
        headers: HeaderMap::new(),
        client_ip: None,
        body: Bytes::new(),
    };
    let user = admitted_subject(BTreeMap::new(), None, true).unwrap();
    let marks = AgentOnly.admission_marks(&user);
    assert!(marks.admitted_user_subject);
    assert!(!marks.explicit_grants_only);
    assert!(
        AgentOnly
            .admission_marks(&with_explicit_grants_only(user.clone()))
            .explicit_grants_only
    );
    assert!(matches!(
        AgentOnly.pre_db_read_checks(&request).await,
        Err(GateFailure::Rejected(OutsideRoster))
    ));
    assert!(matches!(
        AgentOnly.route_allowed(&user, &request),
        Err(GateFailure::Rejected(OutsideRoster))
    ));
    assert!(matches!(
        AgentOnly.common_checks(&user, &request).await,
        Err(GateFailure::Rejected(OutsideRoster))
    ));
    AgentOnly.expand_permission_list(&[]).unwrap_err();
    AgentOnly.server_id_for_tool("tool").unwrap_err();
    AgentOnly
        .resolve_toolset_scope(&[], true)
        .await
        .unwrap_err();
}

#[tokio::test]
async fn roster_permissions_use_the_team_database_and_cache() {
    let state = state_for(&empty_config());
    let services = AgentServices::new(&state.config, &state.shared);
    let offline = RosterPermissions(&services.callers.teams);
    assert!(!offline.has_database());
    let reads = caller_reads(&state, &Arc::new(Groups::default()));
    let permissions = RosterPermissions(&reads.teams);
    assert!(permissions.has_database());
    assert_eq!(permissions.management_ttl().to_bits(), 60.0_f64.to_bits());
    permissions.permission("grant", false).await.unwrap_err();
}

#[tokio::test]
async fn roster_expansion_uses_the_shared_mcp_registry() {
    let state = state_for(&empty_config());
    let servers = &state.shared.mcp_registry.servers;
    let registry = RegistryExpansion(servers);
    let server =
        serde_json::from_str(r#"{"server_id":"registered","name":"support","transport":"http"}"#)
            .unwrap();
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *servers.write().await = ServerRegistry::new(settings, vec![server], Vec::new());
    assert_eq!(registry.registry_server_ids().await, ["registered"]);
    let identifiers = vec![String::from("support"), String::from("support")];
    let tools = BTreeMap::from([(String::from("support"), vec![String::from("tool")])]);
    let expanded = BTreeMap::from([(String::from("registered"), vec![String::from("tool")])]);
    assert_eq!(
        ExpansionReads::expand_permission_list(&registry, &identifiers),
        ["registered"]
    );
    assert_eq!(
        ExpansionReads::expand_tool_permissions(&registry, Some(&tools)),
        expanded
    );
    assert_eq!(
        RegistryGrantReads::expand_permission_list(&registry, &identifiers).await,
        ["registered"]
    );
    assert_eq!(
        RegistryGrantReads::expand_tool_permissions(&registry, Some(&tools)).await,
        expanded
    );
}

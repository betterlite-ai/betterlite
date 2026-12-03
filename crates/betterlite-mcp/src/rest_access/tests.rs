#![cfg(test)]

use crate::registry::servers::{RegistrySettings, ServerRegistry};
use crate::server_record::MCPServer;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

pub(super) fn server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"test-id","name":"test-name","alias":"test-alias","server_name":"test-server","transport":"http","auth_type":"oauth2","delegate_auth_to_upstream":true}"#).unwrap()
}

pub(super) fn auth(user: &str) -> UserAPIKeyAuth {
    let encoded = format!(r#"{{"user_id":"{user}"}}"#);
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(&encoded).unwrap())).unwrap()
}

pub(super) fn registry(servers: Vec<MCPServer>) -> ServerRegistry {
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    )
}

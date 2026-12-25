#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_server_mcp::mcp::credential_write::{AuthRequest, JwtAdmission as _, JwtFault};
use http::{HeaderMap, Method};
use secrecy::SecretString;

use super::ServerJwt;
use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::McpIdentity;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const WRITE_ROUTE: &str = "/v1/mcp/server/github/oauth-user-credential";

fn jwt_switched_on() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  enable_jwt_auth: true\n")
    .unwrap()
}

fn identity(config: &Config) -> (Arc<ServerState>, McpIdentity) {
    let state = state_for(config);
    let core = McpCore::build(config, &state.shared);
    let identity = McpIdentity::build(&core, &state);
    (state, identity)
}

fn token() -> SecretString {
    SecretString::from("header.payload.signature")
}

// open-source betterlite has premium_user false and this proxy has no database, so the switch alone keeps it off
#[tokio::test]
async fn jwt_admission_stays_off_without_a_database_even_when_enable_jwt_auth_is_true() {
    let (state, built) = identity(&jwt_switched_on());
    assert!(state.auth_backend_dispatch.settings.flags.enable_jwt_auth.0);
    assert!(state.shared.db.is_none());
    assert!(!built.bridge.jwt.enabled());
    assert!(!built.bridge.jwt.mapping_configured());
}

#[tokio::test]
async fn the_bridge_reads_the_server_it_was_built_from() {
    let (state, built) = identity(&jwt_switched_on());
    let held = built.bridge.jwt.state.upgrade().unwrap();
    assert!(Arc::ptr_eq(&held, &state));
    assert!(Arc::ptr_eq(
        &built.bridge.settings.derived_keys,
        &built.settings.derived_keys
    ));
}

// the JWT stage's install refuses a switch with no verifier, a 500 ProxyException, and no read falls open
#[tokio::test]
async fn jwt_reads_fault_when_the_jwt_stage_has_no_verifier() {
    let (_state, built) = identity(&jwt_switched_on());
    let headers = HeaderMap::new();
    let request = AuthRequest {
        headers: &headers,
        method: &Method::POST,
        write_route: Some(WRITE_ROUTE),
    };
    let authorized = built.bridge.jwt.authorize(&token(), request).await;
    assert!(matches!(authorized, Err(JwtFault::Validation { kind }) if kind == "ProxyException"));
    let resolved = built.bridge.jwt.resolve_identity(&token()).await;
    assert!(matches!(resolved, Err(JwtFault::Validation { kind }) if kind == "ProxyException"));
}

#[tokio::test]
async fn a_dropped_server_faults_the_key_mapping_read() {
    let jwt = ServerJwt {
        state: Weak::new(),
        enabled: true,
        mapping: true,
    };
    let mapped = jwt.map_to_key(&token()).await;
    assert!(matches!(mapped, Err(JwtFault::Validation { kind }) if kind == "Exception"));
}

// auth_jwt's get_unverified_header raises on an opaque token, so the mapping never reaches the userinfo branch or a read
#[tokio::test]
async fn an_opaque_token_faults_the_key_mapping_before_any_read() {
    let jwt = ServerJwt {
        state: Weak::new(),
        enabled: true,
        mapping: true,
    };
    let mapped = jwt.map_to_key(&SecretString::from("opaque-token")).await;
    assert!(matches!(mapped, Err(JwtFault::Validation { kind }) if kind == "DecodeError"));
}

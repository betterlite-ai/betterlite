#![cfg(test)]

mod callbacks;
mod clients;
mod server;

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::tls::{TlsPolicyError, Verification};
use betterlite_db::mcp_stored_contracts::MCPUpstreamProtocol;
use betterlite_http::tls::TlsError;
use betterlite_mcp::server_health::instructions::ServerInstructions as _;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_tokenizer::count::error::CountError;
use futures_util::FutureExt as _;
use rcgen::generate_simple_self_signed;
use rmcp::model::ProtocolVersion;
use tokio::fs::write;
use tokio::task::yield_now;
use tokio::time::{advance, timeout};
use tokio_util::task::TaskTracker;

use super::UpstreamBuildError;
use super::failure::ServiceInitError;
use super::transport::Services;
use crate::app::mcp::state::McpState;
use crate::app::start;
use crate::app::tests::started_state;
use crate::routes::tests::{empty_config, state_for, state_in};
use crate::server::ServerError;
use crate::server::error::ChatCallsError;
use crate::state::logging_wiring;

#[tokio::test]
async fn one_shared_runtime_and_listing() {
    let state = state_for(&empty_config());
    let first = McpState::shared(&state);
    let second = McpState::shared(&state);
    let upstream = first.upstream.as_ref().unwrap();
    let other = second.upstream.as_ref().unwrap();
    assert!(Arc::ptr_eq(upstream, other));
    let listing = &upstream.listing;
    assert!(Arc::ptr_eq(listing, &other.listing));
    assert!(Arc::ptr_eq(&listing.clients, &upstream.clients));
    assert!(Arc::ptr_eq(&listing.fetcher.runtime, &upstream.runtime));
    assert!(Arc::ptr_eq(
        &listing.registry,
        &state.shared.mcp_registry.servers
    ));
    assert!(Arc::ptr_eq(
        &listing.local_tools,
        &state.shared.mcp_registry.tools
    ));
    assert!(Arc::ptr_eq(&listing.instructions.0, &first.core.health));
    assert!(TaskTracker::ptr_eq(
        &listing.fetcher.tracker,
        &state.shared.http.tracker
    ));
    assert_eq!(listing.timeout, Duration::from_secs(30));
    assert_eq!(listing.prefix_policy, PrefixPolicy::default());
}

#[tokio::test]
async fn client_defaults_and_shared_credentials() {
    let env = BTreeMap::from([("MCP_NPM_CACHE_DIR".to_owned(), String::new())]);
    let state = state_in(&empty_config(), env);
    let mcp = McpState::shared(&state);
    let upstream = mcp.upstream.as_ref().unwrap();
    let services = &upstream.clients.services;
    assert!(Arc::ptr_eq(&services.signer, &state.shared.jwt_signer));
    let credentials = &services.credentials.collaborators;
    let original = &mcp.tokens.resolver.collaborators;
    assert!(Arc::ptr_eq(
        &credentials.oauth_token_store,
        &original.oauth_token_store
    ));
    assert!(Arc::ptr_eq(
        &credentials.exchanged_tokens,
        &original.exchanged_tokens
    ));
    assert!(Arc::ptr_eq(
        &credentials.token_endpoint,
        &original.token_endpoint
    ));
    assert!(Arc::ptr_eq(
        &credentials.token_exchanger,
        &original.token_exchanger
    ));
    assert!(Arc::ptr_eq(&credentials.wall_clock, &original.wall_clock));
    assert!(Arc::ptr_eq(
        &credentials.client_credentials_source,
        &original.client_credentials_source
    ));
    assert!(Arc::ptr_eq(
        &credentials.sso_assertion_store,
        &original.sso_assertion_store
    ));
    let settings = &upstream.clients.settings;
    assert_eq!(settings.timeout, Duration::from_secs(60));
    assert_eq!(settings.npm_cache_dir, "/tmp/.npm_mcp_cache");
    assert_eq!(settings.tls.verification, Verification::Enabled);
    assert!(!settings.stdio.enabled);
}

#[tokio::test]
async fn loaded_client_and_list_policy() {
    let env = BTreeMap::from([
        ("SSL_VERIFY".to_owned(), "false".to_owned()),
        ("SSL_CERT_FILE".to_owned(), "ignored.pem".to_owned()),
        ("MCP_NPM_CACHE_DIR".to_owned(), "/var/cache/npm".to_owned()),
        ("MCP_TOOL_PREFIX_SEPARATOR".to_owned(), "__".to_owned()),
        (
            "LITELLM_USE_SHORT_MCP_TOOL_PREFIX".to_owned(),
            "true".to_owned(),
        ),
        ("LITELLM_ENABLE_MCP_STDIO".to_owned(), "true".to_owned()),
        (
            "LITELLM_MCP_TOOL_LISTING_TIMEOUT".to_owned(),
            "4".to_owned(),
        ),
        ("LITELLM_MCP_CLIENT_TIMEOUT".to_owned(), "12.5".to_owned()),
        ("SERVER_ROOT_PATH".to_owned(), "/proxy".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("")
    .unwrap();
    let state = state_in(&config, env);
    let mcp = McpState::shared(&state);
    let upstream = mcp.upstream.as_ref().unwrap();
    let settings = &upstream.clients.settings;
    assert_eq!(settings.tls.verification, Verification::Disabled);
    assert!(settings.tls.ca_file.is_none());
    assert_eq!(settings.timeout, Duration::from_millis(12_500));
    assert!(settings.stdio.enabled);
    assert_eq!(settings.npm_cache_dir, "/var/cache/npm");
    assert_eq!(settings.scalar_root_path, "/proxy");
    assert_eq!(upstream.listing.timeout, Duration::from_secs(4));
    assert!(upstream.listing.prefix_policy.short_prefix_enabled);
    assert_eq!(upstream.listing.prefix_policy.separator, "__");
}

#[tokio::test]
async fn config_timeout_overrides_env() {
    let env = BTreeMap::from([(
        "LITELLM_MCP_TOOL_LISTING_TIMEOUT".to_owned(),
        "9".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("litellm_settings:\n  mcp_tool_listing_timeout: '0'\n")
    .unwrap();
    let state = state_in(&config, env);
    let mcp = McpState::shared(&state);
    assert_eq!(
        mcp.upstream.as_ref().unwrap().listing.timeout,
        Duration::ZERO
    );
}

#[tokio::test]
async fn loads_custom_trust_roots() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ca.pem");
    let root = generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let path = file.to_str().unwrap().to_owned();
    let env = BTreeMap::from([("SSL_CERT_FILE".to_owned(), path.clone())]);
    let state = state_in(&empty_config(), env);
    let mcp = McpState::shared(&state);
    let upstream = mcp.upstream.as_ref().unwrap();
    // The CA becomes available after route mounting, before startup.
    write(&file, root.cert.pem()).await.unwrap();
    upstream.validate_tls().await.unwrap();
    let tls = &upstream.clients.settings.tls;
    assert_eq!(tls.verification, Verification::CaFile(path.clone()));
    assert_eq!(tls.ca_file.as_ref(), Some(&path));
}

#[tokio::test]
async fn startup_reuses_mounted_runtime() {
    let state = Box::pin(started_state(&empty_config())).await;
    let mounted = state.shared.mcp_area.get().unwrap();
    let upstream = mounted.upstream.as_ref().unwrap();
    Box::pin(start(&state)).await.unwrap();
    let started = McpState::shared(&state);
    assert!(Arc::ptr_eq(upstream, started.upstream.as_ref().unwrap()));
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn invalid_timeout_stops_runtime_build() {
    let mut config = empty_config();
    config.sections.mcp_tool_helpers.client_timeout = -1.0_f64;
    let state = state_for(&config);
    let ServerError::McpUpstream(error) = Box::pin(start(&state)).await.unwrap_err() else {
        panic!("expected an MCP startup failure");
    };
    assert!(matches!(error.as_ref(), UpstreamBuildError::Timeout(_)));
}

#[tokio::test]
async fn rejects_bad_tls_policy() {
    let env = BTreeMap::from([("SSL_SECURITY_LEVEL".to_owned(), "2".to_owned())]);
    let state = state_in(&empty_config(), env);
    let ServerError::McpUpstream(error) = Box::pin(start(&state)).await.unwrap_err() else {
        panic!("expected an MCP TLS policy failure");
    };
    assert!(matches!(
        error.as_ref(),
        UpstreamBuildError::Policy(TlsPolicyError::SecurityLevel)
    ));
    let Err(failure) = Services::shared(&state).await else {
        panic!("sampling accepted an invalid TLS policy");
    };
    assert_eq!(failure.source().unwrap().to_string(), error.to_string());
    let ServiceInitError::Upstream(source) = failure else {
        panic!("expected an upstream initialization error");
    };
    assert!(Arc::ptr_eq(&source, &error));
}

#[tokio::test]
async fn sampling_keeps_chat_cause() {
    let state = state_for(&empty_config());
    let counter = ChatCallsError::from(CountError::LimitsOverflow);
    let slot = &state.chat_calls.cell;
    let Err(error) = slot.get_or_init(|| Err(Arc::new(counter))) else {
        panic!("fixture already initialized chat calls");
    };
    let Err(failure) = Services::shared(&state).await else {
        panic!("sampling accepted an invalid chat runtime");
    };
    assert_eq!(failure.source().unwrap().to_string(), error.to_string());
    let ServiceInitError::Chat(source) = failure else {
        panic!("expected a chat initialization error");
    };
    assert!(Arc::ptr_eq(&source, error));
}

#[tokio::test]
async fn validates_ca_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.pem");
    let env = BTreeMap::from([(
        "SSL_CERT_FILE".to_owned(),
        missing.to_str().unwrap().to_owned(),
    )]);
    let state = state_in(&empty_config(), env);
    let mcp = McpState::shared(&state);
    let upstream = mcp.upstream.as_ref().unwrap();
    let cached = upstream.validate_tls().await.unwrap_err();
    // MCP startup reads this registry before priming discovery. A late check would block here.
    let registry = mcp.core.registry.servers.write().await;
    let result = Box::pin(start(&state)).now_or_never().unwrap();
    drop(registry);
    let ServerError::McpUpstream(error) = result.unwrap_err() else {
        panic!("expected the cached MCP startup failure");
    };
    assert!(Arc::ptr_eq(&cached, &error));
    assert!(matches!(
        error.as_ref(),
        UpstreamBuildError::Tls(TlsError::ReadCa(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_the_fetcher() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let fetcher = &mcp.upstream.as_ref().unwrap().listing.fetcher;
    yield_now().await;
    advance(Duration::from_millis(100)).await;
    yield_now().await;
    assert!(!fetcher.cancelled.is_cancelled());
    state.shared.shutdown.start_shutdown();
    advance(Duration::from_millis(100)).await;
    timeout(Duration::from_secs(1), fetcher.cancelled.cancelled())
        .await
        .unwrap();
    assert!(mcp.core.health_sources.cancel.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn closing_tracker_cancels_fetcher() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let tracker = &state.shared.http.tracker;
    assert!(tracker.close());
    let fetcher = &mcp.upstream.as_ref().unwrap().listing.fetcher;
    timeout(Duration::from_secs(1), fetcher.cancelled.cancelled())
        .await
        .unwrap();
    assert!(!state.shared.shutdown.is_shutting_down());
}

#[tokio::test]
async fn probe_cooldown_is_shared() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let cache = &mcp.upstream.as_ref().unwrap().listing.instructions;
    let record = serde_json::from_str(
        r#"{"server_id":"weather","name":"Weather tools","transport":"http"}"#,
    )
    .unwrap();
    assert!(!cache.instructions_are_ready(&record));
    assert!(!cache.last_probe_within_cooldown("weather"));
    cache.ensure_instructions_cached(&record).await;
    assert!(cache.last_probe_within_cooldown("weather"));
    assert!(cache.instructions_are_ready(&record));
    assert!(mcp.core.health.last_probe_within_cooldown("weather"));
    cache.record_instructions_probe("another");
    assert!(mcp.core.health.last_probe_within_cooldown("another"));
}

#[tokio::test]
async fn real_clients_and_tool_owners() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let upstream = mcp.upstream.as_ref().unwrap();
    let (record, mut tasks, handshake) = server::start(&mcp, |_| {}).await;
    let direct = server::fetch(upstream, &record).await;
    assert_eq!(direct, ["forecast", "history"]);
    let info = handshake.get().unwrap();
    assert_eq!(info.client_info.version, "0.1.0");
    assert!(info.capabilities.sampling.is_none());
    assert!(info.capabilities.elicitation.is_none());
    assert!(!mcp.core.health.instructions_are_ready(&record));
    let tools = Box::pin(upstream.listing.get_tools_for_server("weather")).await;
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["weather-forecast", "weather-history"]
    );
    assert!(mcp.core.health.instructions_are_ready(&record));
    tasks.shutdown().await;
    let second = McpState::shared(&state);
    let listing = &second.upstream.as_ref().unwrap().listing;
    assert!(Arc::ptr_eq(&listing.owners.0, &second.core.registry.owners));
    let owners = second.core.registry.owners.read().unwrap();
    assert_eq!(owners.mapping["forecast"], "weather");
    assert_eq!(owners.mapping["history"], "weather");
    assert_eq!(owners.mapping["weather-forecast"], "weather");
    assert_eq!(owners.mapping["weather-history"], "weather");
}

#[tokio::test]
async fn explicit_protocol_version() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let (record, mut tasks, handshake) = server::start(&mcp, |server| {
        server.fields.protocol_version = Some(MCPUpstreamProtocol::Mar2025);
    })
    .await;
    let tools = server::fetch(mcp.upstream.as_ref().unwrap(), &record).await;
    assert_eq!(tools.len(), 2);
    let info = handshake.get().unwrap();
    assert_eq!(info.protocol_version, ProtocolVersion::V_2025_03_26);
    assert_eq!(info.client_info.name, "litellm");
    assert_eq!(info.client_info.version, "1.105.1");
    tasks.shutdown().await;
}

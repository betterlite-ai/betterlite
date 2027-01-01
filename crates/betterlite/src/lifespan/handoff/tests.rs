#![cfg(test)]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::ptr;
use std::sync::{Arc, Mutex};

use betterlite_server::server::listener::{ListenerOptions, RequestLimit, TlsFiles};

use crate::job_scheduler::BoxFuture;
use crate::lifespan::ports::{ProxyServe, ServeAddress, ServeApp, ServeError};
use crate::lifespan::tests::handoff_support::{
    Extra, HandoffSetup, PLAIN, address as pointer, address_of, start_handoff,
};
use crate::lifespan::tests::run_with_serve;

// records where the values it was handed live, named as start's steps record them
struct CapturingServe {
    seen: Arc<Mutex<Vec<String>>>,
    listener: ListenerOptions,
}

impl ProxyServe for CapturingServe {
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        _environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let inputs = app.inputs(address);
        assert_eq!(inputs.listener, self.listener);
        let startup = &inputs.startup;
        let handed = [
            format!("serves on {}:{}", inputs.host, inputs.port),
            format!("startup_event router {}", pointer(&startup.router)),
            format!("startup_event logging {}", pointer(&startup.proxy_logging)),
            format!(
                "targets spend_counter {}",
                pointer(&startup.spend_counter_cache)
            ),
            format!("targets auth {}", pointer(&startup.auth_cache)),
        ];
        self.seen.lock().unwrap().extend(handed);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn handoff_outputs_share_the_database_and_redis_handles() {
    let setup = HandoffSetup {
        extras: &[Extra::Database, Extra::Usage, Extra::Buffer],
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let store = &started.database.as_ref().unwrap().store;
    assert!(Arc::ptr_eq(outputs.db.as_ref().unwrap(), store));
    assert!(Arc::ptr_eq(&outputs.redis.factory, &started.redis_factory));
    let usage = started.usage_redis.as_ref().unwrap();
    assert!(Arc::ptr_eq(outputs.redis.usage.as_ref().unwrap(), usage));
    let buffer = started.buffer_redis.as_ref().unwrap();
    assert!(Arc::ptr_eq(outputs.redis.buffer.as_ref().unwrap(), buffer));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_carry_the_routed_stores() {
    let setup = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(setup).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let database = started.database.as_ref().unwrap();
    let routed = outputs.routed_db.as_ref().unwrap();
    assert!(Arc::ptr_eq(&routed.writer, &database.store));
    assert!(Arc::ptr_eq(&routed.reader, &database.reader));
    assert!(Arc::ptr_eq(&routed.availability, &database.availability));
    assert!(Arc::ptr_eq(&database.reader, &database.store));
    let filled = started.reader_slot.get().unwrap();
    assert!(Arc::ptr_eq(filled, &database.reader));
    drop(outputs);
    handoff.stop().await;
    let plain = start_handoff(PLAIN).await;
    assert!(plain.started().outputs().routed_db.is_none());
    assert!(plain.started().reader_slot.get().is_none());
    plain.stop().await;
}

#[tokio::test]
async fn handoff_outputs_share_the_caches() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(&outputs.auth_cache, &started.auth_cache.cache));
    assert!(Arc::ptr_eq(&outputs.cache.slot, &started.cache.slot));
    assert!(Arc::ptr_eq(&outputs.cache.reinit, &started.cache.reinit));
    assert!(Arc::ptr_eq(
        &outputs.cache.settings,
        &started.cache.settings
    ));
    assert!(Arc::ptr_eq(&outputs.cache_writes, &started.cache_writes));
    assert!(Arc::ptr_eq(
        &outputs.spend_counter_cache,
        &started.spend_counter_cache
    ));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_share_the_request_services() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(&outputs.live_secrets.lookup, &started.secrets));
    assert!(Arc::ptr_eq(
        &outputs.legacy_providers,
        &started.legacy_providers
    ));
    assert!(Arc::ptr_eq(&outputs.plugins, &started.plugins));
    assert!(Arc::ptr_eq(&outputs.jwt_signer, &started.jwt_signer));
    assert!(Arc::ptr_eq(&outputs.proxy_logging, &started.proxy_logging));
    assert!(Arc::ptr_eq(&outputs.router, &started.router));
    assert!(Arc::ptr_eq(&outputs.credentials, &started.credentials));
    assert!(Arc::ptr_eq(&outputs.proxy_config, &started.proxy_config));
    assert!(Arc::ptr_eq(&outputs.prompts, &started.prompts));
    assert!(Arc::ptr_eq(&outputs.agents, &started.agents));
    assert!(Arc::ptr_eq(&outputs.python_hooks, &started.python_hooks));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_live_secrets_share_the_lookup() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let live = &outputs.live_secrets;
    assert!(Arc::ptr_eq(&live.lookup, &started.secrets));
    assert!(Arc::ptr_eq(&live.environment, &started.environment));
    let router_secrets = started
        .config_sync
        .shared
        .pass_through
        .credentials
        .read()
        .unwrap()
        .secrets
        .clone();
    assert!(Arc::ptr_eq(&router_secrets.lookup, &live.lookup));
    assert!(Arc::ptr_eq(&router_secrets.environment, &live.environment));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_share_the_process_runtime() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(
        &outputs.periodic_reloads,
        &started.periodic_reloads
    ));
    assert!(Arc::ptr_eq(
        &outputs.gateway_requests,
        &started.gateway_requests
    ));
    assert!(Arc::ptr_eq(
        &outputs.vantage_loggers,
        &started.vantage_loggers
    ));
    assert!(Arc::ptr_eq(
        &outputs.spend_producer,
        &started.spend_producer
    ));
    assert!(Arc::ptr_eq(
        &outputs.failure_alerts,
        &started.failure_alerts
    ));
    assert!(Arc::ptr_eq(
        &outputs.prometheus_registry,
        &started.prometheus_registry
    ));
    assert!(Arc::ptr_eq(&outputs.in_flight, &started.in_flight));
    assert!(Arc::ptr_eq(&outputs.shutdown, &started.shutdown));
    assert!(Arc::ptr_eq(
        &outputs.live_secrets.environment,
        &started.environment
    ));
    let held = address_of(&*outputs.model_reconcile_lock);
    assert_eq!(held, address_of(&*started.model_reconcile_lock));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_without_a_database_or_redis() {
    let handoff = start_handoff(PLAIN).await;
    let outputs = handoff.started().outputs();
    assert!(outputs.db.is_none());
    assert!(outputs.redis.usage.is_none());
    assert!(outputs.redis.buffer.is_none());
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_reach_the_server() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = ListenerOptions {
        keep_alive_seconds: 31,
        limit_concurrency: NonZeroUsize::new(8),
        max_requests: Some(RequestLimit {
            limit: 250,
            jitter: 17,
        }),
        tls: Some(TlsFiles {
            certfile: PathBuf::from("server.crt"),
            keyfile: PathBuf::from("server.key"),
        }),
    };
    let serve = CapturingServe {
        listener: listener.clone(),
        seen: Arc::clone(&seen),
    };
    let pointers = run_with_serve(Arc::new(serve), listener).await;
    let handed = seen.lock().unwrap().clone();
    assert_eq!(handed.len(), 5_usize);
    assert_eq!(handed[0], "serves on 127.0.0.1:4000");
    assert!(
        handed[1..].iter().all(|entry| pointers.contains(entry)),
        "{handed:?} is not all in {pointers:?}"
    );
}

#[tokio::test]
async fn handoff_outputs_model_sync_shares_the_arcs() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let group = &started.model_sync;
    let shared = &outputs.model_sync;
    assert!(Arc::ptr_eq(&shared.deployment_sync, &group.sync_port));
    assert!(Arc::ptr_eq(&shared.cost_map, &group.cost_map));
    assert!(Arc::ptr_eq(&shared.beta_headers, &group.beta_headers));
    let leases = &group.spend_leases;
    assert!(Arc::ptr_eq(&shared.spend_lock, &leases.manager));
    assert!(Arc::ptr_eq(&shared.lock_events, &leases.events));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_model_sync_catalog_is_the_deployment_sync() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let catalog = Arc::as_ptr(&outputs.model_sync.auto_router_catalog);
    let sync = Arc::as_ptr(&started.model_sync.deployment_sync);
    assert!(ptr::addr_eq(catalog, sync));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_model_sync_eviction_is_the_deployment_sync() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let eviction = Arc::as_ptr(&outputs.model_sync.eviction);
    let sync = Arc::as_ptr(&started.model_sync.deployment_sync);
    assert!(ptr::addr_eq(eviction, sync));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_model_sync_read_through_is_empty_without_a_database() {
    let handoff = start_handoff(PLAIN).await;
    let outputs = handoff.started().outputs();
    assert!(outputs.model_sync.model_read_through.is_none());
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_model_sync_read_through_is_the_one_start_made() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let held = outputs.model_sync.model_read_through.as_ref().unwrap();
    let made = started.model_sync.model_read_through.as_ref().unwrap();
    assert!(Arc::ptr_eq(held, made));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_config_sync_shares_the_arcs() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let group = &started.config_sync.shared;
    let shared = &outputs.config_sync;
    assert!(Arc::ptr_eq(&shared.pass_through, &group.pass_through));
    assert!(Arc::ptr_eq(&shared.config_overlay, &group.config_overlay));
    assert!(Arc::ptr_eq(
        &shared.runtime_overrides,
        &group.runtime_overrides
    ));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_model_sync_catalog_reload_is_the_timer_source() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let routes = Arc::as_ptr(&outputs.model_sync.catalog_reload);
    let timer = Arc::as_ptr(&started.model_sync.reload_sources.cost_map);
    assert!(ptr::addr_eq(routes, timer));
    assert!(outputs.model_sync.reload_config.is_none());
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_live_config_is_the_overlays_own_lock() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let group = &started.config_sync;
    let live = group.overlay.lock().await.live_config();
    let shared = &outputs.config_sync;
    assert!(Arc::ptr_eq(&shared.live_config, &live));
    assert!(Arc::ptr_eq(&shared.cipher, &group.shared.cipher));
    assert!(Arc::ptr_eq(
        &shared.config_cache,
        &group.shared.config_cache
    ));
    drop(outputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_model_sync_reload_config_is_the_one_start_made() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let held = outputs.model_sync.reload_config.as_ref().unwrap();
    let made = started.config_sync.reload_config.as_ref().unwrap();
    assert!(Arc::ptr_eq(held, made));
    drop(outputs);
    handoff.stop().await;
}

// the server's retries share the reconnect the opened database carries, so a start without one hands over neither
#[tokio::test]
async fn handoff_outputs_carry_the_database_reconnect() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let outputs = started.outputs();
    let opened = started.database.as_ref().unwrap();
    let carried = outputs.db_reconnect.as_ref().unwrap();
    assert!(Arc::ptr_eq(carried, opened.reconnect.as_ref().unwrap()));
    assert!(Arc::ptr_eq(outputs.db.as_ref().unwrap(), &opened.store));
    drop(outputs);
    handoff.stop().await;
    let plain = start_handoff(PLAIN).await;
    let without = plain.started().outputs();
    assert!(without.db.is_none());
    assert!(without.db_reconnect.is_none());
    drop(without);
    plain.stop().await;
}

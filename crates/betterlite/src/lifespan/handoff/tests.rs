#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::job_scheduler::BoxFuture;
use crate::lifespan::ports::{ProxyServe, ServeAddress, ServeApp, ServeError};
use crate::lifespan::tests::handoff_support::{
    Extra, HandoffSetup, PLAIN, address as pointer, address_of, start_handoff,
};
use crate::lifespan::tests::run_with_serve;

// records where the values it was handed live, named as start's steps record them
struct CapturingServe {
    seen: Arc<Mutex<Vec<String>>>,
}

impl ProxyServe for CapturingServe {
    fn run<'serve>(
        &'serve self,
        app: ServeApp,
        _environment: &'serve BTreeMap<String, String>,
        address: ServeAddress<'serve>,
    ) -> BoxFuture<'serve, Result<(), ServeError>> {
        let inputs = app.inputs(address);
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
    let src = handoff.started();
    let out = src.outputs();
    let store = &src.database.as_ref().unwrap().store;
    assert!(Arc::ptr_eq(out.db.as_ref().unwrap(), store));
    assert!(Arc::ptr_eq(&out.redis.factory, &src.redis_factory));
    let usage = src.usage_redis.as_ref().unwrap();
    assert!(Arc::ptr_eq(out.redis.usage.as_ref().unwrap(), usage));
    let buffer = src.buffer_redis.as_ref().unwrap();
    assert!(Arc::ptr_eq(out.redis.buffer.as_ref().unwrap(), buffer));
    drop(out);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_share_the_caches() {
    let handoff = start_handoff(PLAIN).await;
    let src = handoff.started();
    let out = src.outputs();
    assert!(Arc::ptr_eq(&out.auth_cache, &src.auth_cache.cache));
    assert!(Arc::ptr_eq(&out.response_cache, &src.cache.slot));
    assert!(Arc::ptr_eq(&out.cache_reinit, &src.cache.reinit));
    assert!(Arc::ptr_eq(&out.cache_settings, &src.cache.settings));
    assert!(Arc::ptr_eq(&out.cache_writes, &src.cache_writes));
    let counter = &src.spend_counter_cache;
    assert!(Arc::ptr_eq(&out.spend_counter_cache, counter));
    drop(out);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_share_the_request_services() {
    let handoff = start_handoff(PLAIN).await;
    let src = handoff.started();
    let out = src.outputs();
    assert!(Arc::ptr_eq(&out.secrets, &src.secrets));
    assert!(Arc::ptr_eq(&out.plugins, &src.plugins));
    assert!(Arc::ptr_eq(&out.jwt_signer, &src.jwt_signer));
    assert!(Arc::ptr_eq(&out.proxy_logging, &src.proxy_logging));
    assert!(Arc::ptr_eq(&out.router, &src.router));
    assert!(Arc::ptr_eq(&out.credentials, &src.credentials));
    assert!(Arc::ptr_eq(&out.proxy_config, &src.proxy_config));
    assert!(Arc::ptr_eq(&out.prompts, &src.prompts));
    assert!(Arc::ptr_eq(&out.agents, &src.agents));
    assert!(Arc::ptr_eq(&out.python_hooks, &src.python_hooks));
    drop(out);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_outputs_share_the_process_runtime() {
    let handoff = start_handoff(PLAIN).await;
    let src = handoff.started();
    let out = src.outputs();
    assert!(Arc::ptr_eq(&out.periodic_reloads, &src.periodic_reloads));
    assert!(Arc::ptr_eq(&out.gateway_requests, &src.gateway_requests));
    assert!(Arc::ptr_eq(&out.vantage_loggers, &src.vantage_loggers));
    assert!(Arc::ptr_eq(&out.spend_producer, &src.spend_producer));
    assert!(Arc::ptr_eq(&out.failure_alerts, &src.failure_alerts));
    let registry = &src.prometheus_registry;
    assert!(Arc::ptr_eq(&out.prometheus_registry, registry));
    assert!(Arc::ptr_eq(&out.in_flight, &src.in_flight));
    assert!(Arc::ptr_eq(&out.shutdown, &src.shutdown));
    assert!(Arc::ptr_eq(&out.environment, &src.environment));
    let held = address_of(&*out.model_reconcile_lock);
    assert_eq!(held, address_of(&*src.model_reconcile_lock));
    drop(out);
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
    let serve = CapturingServe {
        seen: Arc::clone(&seen),
    };
    let pointers = run_with_serve(Arc::new(serve)).await;
    let handed = seen.lock().unwrap().clone();
    assert_eq!(handed.len(), 5_usize);
    assert_eq!(handed[0], "serves on 127.0.0.1:4000");
    assert!(
        handed[1..].iter().all(|entry| pointers.contains(entry)),
        "{handed:?} is not all in {pointers:?}"
    );
}

#![cfg(test)]

use std::fs;
use std::sync::Arc;

use betterlite_logging::registry::phases::CallbackList;

use crate::lifespan::error::LifespanError;
use crate::lifespan::tests::handoff_support::{
    Extra, HandoffSetup, PLAIN, address, count, limiter_loggers, run_proxy_entries, start_handoff,
};
use crate::lifespan::tests::position;

const REFERENCE_CONFIG: &str = "general_settings:\n  master_key: sk-test\nenvironment_variables:\n  TARGET_VALUE: os.environ/SOURCE_VALUE\n";

const PROMPT_CONFIG: &str = "general_settings:\n  master_key: sk-test\nprompts:\n  - prompt_id: greeting\n    litellm_params:\n      prompt_integration: dotprompt\n";

const VECTOR_CONFIG: &str = "general_settings:\n  master_key: sk-test\nvector_store_registry:\n  - vector_store_name: docs\n    litellm_params:\n      vector_store_id: vs-1\n      custom_llm_provider: openai\n";

#[tokio::test]
async fn handoff_serves_between_halves() {
    let entries = run_proxy_entries().await;
    let served = position(&entries, "serve 127.0.0.1:4000 models=0 azure=None");
    assert!(position(&entries, "model_info_refresh") < served);
    assert!(served < position(&entries, "step PauseScheduledJobs"));
    assert_eq!(entries.last().map(String::as_str), Some("flush_langfuse"));
}

#[tokio::test]
async fn handoff_redis_factory_is_one() {
    let buffered = HandoffSetup {
        extras: &[Extra::Buffer],
        ..PLAIN
    };
    let handoff = start_handoff(buffered).await;
    let factory = address(&handoff.started().redis_factory);
    assert_eq!(handoff.pointer("select_usage_redis factory"), factory);
    assert_eq!(handoff.pointer("build_buffer_redis factory"), factory);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_targets_are_started() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let spend = address(&started.spend_counter_cache);
    assert_eq!(handoff.pointer("targets spend_counter"), spend);
    let sso = address(&started.cli_sso_cache);
    assert_eq!(handoff.pointer("targets cli_sso"), sso);
    let auth = address(&started.auth_cache.cache);
    assert_eq!(handoff.pointer("targets auth"), auth);
    let config = address(&started.cache.reinit.attach.config);
    assert_eq!(handoff.pointer("targets config"), config);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_event_follows_buffer() {
    let buffered = HandoffSetup {
        extras: &[Extra::Buffer],
        ..PLAIN
    };
    let handoff = start_handoff(buffered).await;
    let entries = handoff.entries();
    let event = position(&entries, "startup_event");
    assert!(position(&entries, "select_usage_redis") < event);
    assert!(position(&entries, "build_buffer_redis") < event);
    assert!(event < position(&entries, "jwt_auth memory=60.0 redis=None"));
    let started = handoff.started();
    let logging = address(&started.proxy_logging);
    assert_eq!(handoff.pointer("startup_event logging"), logging);
    assert_eq!(
        handoff.pointer("startup_event router"),
        address(&started.router)
    );
    let buffer = started.buffer_redis.as_ref().unwrap();
    assert_eq!(handoff.pointer("startup_event redis"), address(buffer));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_router_uses_the_handle() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    assert!(started.router.get().is_some());
    let cache_router = address(&started.cache.reinit.env.router);
    assert_eq!(cache_router, address(&started.router));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_router_takes_usage() {
    let with_usage = HandoffSetup {
        extras: &[Extra::Usage],
        ..PLAIN
    };
    let handoff = start_handoff(with_usage).await;
    let started = handoff.started();
    let usage = started.usage_redis.as_ref().unwrap();
    let router = started.router.get().unwrap();
    let attached = router.redis_cache().unwrap();
    assert_eq!(address(&attached), address(usage));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_database_gets_started() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let alerts = address(&started.failure_alerts);
    assert_eq!(handoff.pointer("database_setup reporter"), alerts);
    let state = address(&started.proxy_state);
    assert_eq!(handoff.pointer("database_setup state"), state);
    let availability = address(&started.availability);
    assert_eq!(handoff.pointer("database_setup availability"), availability);
    let secrets = address(&started.secrets);
    assert_eq!(handoff.pointer("database_setup lookup"), secrets);
    let store = started.store_slot.get().unwrap();
    let database = started.database.as_ref().unwrap();
    assert_eq!(address(store), address(&database.store));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_prompts_reach_started() {
    let with_prompt = HandoffSetup {
        config: PROMPT_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_prompt).await;
    let started = handoff.started();
    let prompts = started.prompts.read().await;
    assert!(
        prompts
            .in_memory_prompts
            .contains_key("greeting::development")
    );
    drop(prompts);
    let callbacks = started.callbacks.read().await;
    let listed = callbacks.list_identities(CallbackList::Callbacks);
    let manager = "CustomPromptManagement";
    assert!(listed.iter().any(|identity| identity.class_name == manager));
    drop(callbacks);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_vector_stores_are_one() {
    let with_store = HandoffSetup {
        config: VECTOR_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_store).await;
    let started = handoff.started();
    let object_sync = &started.config_sync.object_sync.vector_stores;
    assert!(Arc::ptr_eq(&started.vector_stores, object_sync));
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(&started.vector_stores, &outputs.vector_stores));
    drop(outputs);
    let stores = started.vector_stores.stores.read().unwrap();
    let ids: Vec<Option<&str>> = stores
        .as_ref()
        .unwrap()
        .stores
        .iter()
        .map(|store| store.vector_store_id.as_deref())
        .collect();
    assert_eq!(ids, vec![Some("vs-1")]);
    drop(stores);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_legacy_limiter_swaps() {
    let legacy = HandoffSetup {
        extras: &[Extra::LegacyLimiter],
        ..PLAIN
    };
    let handoff = start_handoff(legacy).await;
    assert_eq!(limiter_loggers(handoff.started()), 1);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_no_limiter_by_default() {
    let handoff = start_handoff(PLAIN).await;
    assert_eq!(limiter_loggers(handoff.started()), 0);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_hooks_are_the_input() {
    let handoff = start_handoff(PLAIN).await;
    let hooks = address(&handoff.started().python_hooks);
    assert_eq!(hooks, handoff.input_hooks());
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_prometheus_folder() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().to_str().unwrap();
    let environment = [("PROMETHEUS_MULTIPROC_DIR", path)];
    let with_folder = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_folder).await;
    let registry = &handoff.started().prometheus_registry;
    assert_eq!(registry.multiprocess_dir(), Some(folder.path()));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_no_prometheus_folder() {
    let handoff = start_handoff(PLAIN).await;
    let registry = &handoff.started().prometheus_registry;
    assert_eq!(registry.multiprocess_dir(), None);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_prometheus_file_stops() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("metrics");
    fs::write(&file, "").unwrap();
    let path = file.to_str().unwrap();
    let environment = [("PROMETHEUS_MULTIPROC_DIR", path)];
    let with_file = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_file).await;
    let error = handoff.startup.as_ref().err();
    assert!(matches!(error, Some(LifespanError::Multiprocess { .. })));
    handoff.close().await;
}

#[tokio::test]
async fn handoff_failure_closes_pool() {
    let failing = HandoffSetup {
        extras: &[Extra::Database, Extra::Tracked, Extra::LateFailure],
        ..PLAIN
    };
    let handoff = start_handoff(failing).await;
    let error = handoff.startup.as_ref().err();
    assert!(matches!(error, Some(LifespanError::Step(_))));
    assert!(handoff.opened_pool_closed());
    assert_eq!(count(&handoff.entries(), "tracked_task_stopped"), 1);
    handoff.close().await;
}

#[tokio::test]
async fn handoff_tracker_drains_early() {
    let tracked = HandoffSetup {
        extras: &[Extra::Tracked],
        ..PLAIN
    };
    let entries = start_handoff(tracked).await.stop().await;
    let drained = position(&entries, "tracked_task_stopped");
    assert!(drained < position(&entries, "step DisconnectResponseCache"));
}

#[tokio::test]
async fn handoff_drains_once_each() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let entries = start_handoff(with_database).await.stop().await;
    assert_eq!(count(&entries, "step FlushGatewayRequests"), 1);
    assert_eq!(count(&entries, "step DrainSpendProducer"), 1);
}

#[tokio::test]
async fn handoff_lookup_feeds_overlay() {
    let environment = [("SOURCE_VALUE", "resolved")];
    let with_reference = HandoffSetup {
        config: REFERENCE_CONFIG,
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_reference).await;
    let overlay = handoff.started().environment.lock().await;
    let target = overlay.get("TARGET_VALUE").map(String::as_str);
    assert_eq!(target, Some("resolved"));
    drop(overlay);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_sync_values_first() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let config = handoff.pointer("targets config");
    assert_eq!(config, address(&started.cache.reinit.attach.config));
    assert_ne!(config, address(&started.spend_counter_cache));
    assert_ne!(config, address(&started.cli_sso_cache));
    assert_ne!(config, address(&started.auth_cache.cache));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_proxy_config_from_file() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("config.yaml");
    fs::write(
        &file,
        "general_settings:\n  master_key: sk-test\nmodel_list: []\n",
    )
    .unwrap();
    let path = file.to_str().unwrap();
    let environment = [("CONFIG_FILE_PATH", path)];
    let with_file = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_file).await;
    let state = &handoff.started().proxy_config;
    assert_eq!(state.config_file_path, file);
    let general = &state.snapshot["general_settings"];
    assert_eq!(general.get("master_key").unwrap(), "sk-test");
    handoff.stop().await;
}

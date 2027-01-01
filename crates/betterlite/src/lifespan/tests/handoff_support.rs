use std::collections::BTreeMap;
use std::fs;
use std::ptr;
use std::sync::Arc;

use super::TRACING_CONFIG;
use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_server::proxy_logging::adapters::limiter::legacy::CLASS_NAME;
use betterlite_server::routing::strategy_registration;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::shared_state::shared_from_startup;
use betterlite_server::state::ServerState;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tempfile::TempDir;

use super::fakes::StartupStep;
use super::{Answer, BASE_CONFIG, Harness, Prepared, finish_run};
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::background_jobs::{BackgroundJobInputs, RegisteredJobs};
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::cleanup_schedule::schedule::CleanupSchedule;
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{ProxyScheduler, SystemClock};
use crate::lifespan::config_source::{ConfigSource, resolve};
use crate::lifespan::error::LifespanError;
use crate::lifespan::shutdown::{self, ShutdownInputs};
use crate::lifespan::started::Started;
use crate::lifespan::startup::{self, Startup};

pub(crate) fn address<T>(value: &Arc<T>) -> usize
where
    T: ?Sized,
{
    Arc::as_ptr(value).cast::<()>().addr()
}

pub(crate) fn address_of<T>(value: &T) -> usize
where
    T: ?Sized,
{
    ptr::from_ref(value).cast::<()>().addr()
}

pub(crate) fn count(entries: &[String], wanted: &str) -> usize {
    entries.iter().filter(|entry| *entry == wanted).count()
}

pub(crate) fn limiter_loggers(started: &Started) -> usize {
    let mut registry = CallbackRegistry::new(30);
    started
        .proxy_logging
        .register_limiter_loggers(&mut registry);
    let listed = registry.list_identities(CallbackList::Success);
    let legacy = listed.iter().filter(|entry| entry.class_name == CLASS_NAME);
    legacy.count()
}

struct IdleHeartbeat;

#[async_trait]
impl WorkerHeartbeat for IdleHeartbeat {
    async fn beat(&self) {}

    async fn deregister(&self) {}
}

// a stopped scheduler and a startup cleanup attempt that differs from the default, which start carries into the overlay
pub(crate) fn registered_jobs() -> RegisteredJobs {
    let defaults = JobDefaults::from_env(&BTreeMap::new()).unwrap();
    RegisteredJobs {
        scheduler: ProxyScheduler::new(defaults, Arc::new(SystemClock)),
        heartbeat: Arc::new(IdleHeartbeat),
        cleanup: CleanupScheduleState {
            last_attempt: Some(CleanupSchedule::default()),
            reschedule_failed: true,
        },
    }
}

pub(crate) struct Handoff {
    pub(crate) startup: Result<Startup, LifespanError>,
    prepared: Prepared,
    config_directory: Option<TempDir>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extra {
    Buffer,
    Usage,
    Database,
    Tracked,
    LegacyLimiter,
    LateFailure,
    Tracing,
}

pub(crate) struct HandoffSetup<'setup> {
    pub(crate) config: &'setup str,
    pub(crate) environment: &'setup [(&'setup str, &'setup str)],
    pub(crate) extras: &'setup [Extra],
}

pub(crate) const WITH_TRACING: HandoffSetup<'static> = HandoffSetup {
    config: TRACING_CONFIG,
    extras: &[Extra::Tracing],
    ..PLAIN
};

pub(crate) const PLAIN: HandoffSetup<'static> = HandoffSetup {
    config: BASE_CONFIG,
    environment: &[],
    extras: &[],
};

pub(crate) async fn run_proxy_entries() -> Vec<String> {
    let outcome = Harness::new(BASE_CONFIG).run().await;
    outcome.result.unwrap();
    outcome.entries
}

// a file read resolves os.environ references and carries general_settings.plugins, which ConfigLoader rejects
fn stage_config_file(harness: &mut Harness, config: &str) -> Option<TempDir> {
    let explicit = [
        "CONFIG_FILE_PATH",
        "WORKER_CONFIG",
        "LITELLM_CONFIG_BUCKET_NAME",
    ]
    .into_iter()
    .any(|name| harness.environment.contains_key(name));
    if let Ok(ConfigSource::WorkerObject(values)) = resolve(&harness.environment)
        && values.config.is_none()
    {
        let lookup = harness.environment.clone();
        harness.config = ConfigLoader { lookup }.load(config).unwrap();
    }
    if explicit {
        return None;
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    fs::write(&path, config).unwrap();
    harness
        .environment
        .insert("CONFIG_FILE_PATH".to_owned(), path.display().to_string());
    Some(directory)
}

fn stage_extras(harness: &mut Harness, extras: &[Extra]) {
    if extras.contains(&Extra::Buffer) {
        harness.startup.buffer_flag = Some(BoolOrText::Bool(true));
        harness.startup.buffer_redis = Answer::Yes;
    }
    if extras.contains(&Extra::Tracing) {
        harness.startup.tracing = Answer::Yes;
    }
    if extras.contains(&Extra::Usage) {
        harness.startup.usage_redis = Answer::Yes;
    }
    if extras.contains(&Extra::Database) {
        harness.startup.database = Answer::Yes;
        harness
            .environment
            .insert("DATABASE_URL".to_owned(), "postgres://fixture".to_owned());
    }
    if extras.contains(&Extra::LateFailure) {
        let mut failing = harness.startup.steps_that_fail.lock().unwrap();
        failing.push(StartupStep::PromptInjection);
    }
    harness.startup.track_worker_task = extras.contains(&Extra::Tracked);
    if extras.contains(&Extra::LegacyLimiter) {
        harness
            .environment
            .insert(LEGACY_RATE_LIMITING_VARIABLE.to_owned(), "true".to_owned());
    }
}

pub(crate) async fn start_handoff(setup: HandoffSetup<'_>) -> Handoff {
    let mut harness = Harness::new(BASE_CONFIG);
    for (key, value) in setup.environment {
        harness
            .environment
            .insert((*key).to_owned(), (*value).to_owned());
    }
    stage_extras(&mut harness, setup.extras);
    let config_directory = stage_config_file(&mut harness, setup.config);
    let mut prepared = harness.prepare();
    let startup = startup::start(&mut prepared.inputs).await;
    Handoff {
        startup,
        prepared,
        config_directory,
    }
}

impl Handoff {
    pub(crate) fn take_job_inputs(&self) -> Option<BackgroundJobInputs> {
        self.prepared.recording.job_inputs.lock().unwrap().take()
    }

    pub(crate) fn started(&self) -> &Started {
        &self.startup.as_ref().unwrap().started
    }

    pub(crate) fn assert_trace_handoff(&self) {
        let started = self.started();
        let receiver = started.trace_receiver.as_ref().unwrap();
        assert!(Arc::ptr_eq(
            receiver,
            started.outputs().trace_receiver.as_ref().unwrap()
        ));
        let recorded = &self.prepared.recording.receiver;
        assert!(Arc::ptr_eq(recorded, receiver));
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.prepared.log.entries()
    }

    pub(crate) fn pointer(&self, name: &str) -> usize {
        let prefix = format!("{name} ");
        let entries = self.prepared.recording.pointers.entries();
        let found = entries
            .iter()
            .find_map(|entry| entry.strip_prefix(prefix.as_str()))
            .unwrap();
        found.parse().unwrap()
    }

    pub(crate) fn opened_pool_closed(&self) -> bool {
        let held = self.prepared.recording.opened_store.lock().unwrap();
        let store = held.clone().unwrap();
        drop(held);
        store.pool.as_ref().unwrap().is_closed()
    }

    pub(crate) fn input_hooks(&self) -> usize {
        address(&self.prepared.inputs.python_hooks)
    }

    pub(crate) async fn stop(self) -> Vec<String> {
        let Self {
            startup,
            prepared,
            config_directory,
        } = self;
        let started = startup.unwrap().started;
        let inputs = ShutdownInputs {
            steps: prepared.inputs.shutdown.as_ref(),
            python_hooks: prepared.inputs.python_hooks.as_ref(),
        };
        let stopped = shutdown::stop(inputs, started).await;
        finish_run(&prepared.recording, stopped).await.unwrap();
        let entries = prepared.log.entries();
        drop(config_directory);
        entries
    }

    pub(crate) async fn close(&self) {
        finish_run(&self.prepared.recording, Ok(())).await.unwrap();
    }
}

#[tokio::test]
async fn handoff_shares_strategies() {
    let run = start_handoff(PLAIN).await;
    let started = run.started();
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(&started.strategies, &outputs.strategies));
    assert!(outputs.strategies.get().is_none());
    let config = &run.prepared.inputs.config;
    let chat = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    let shared = shared_from_startup(config, &chat, outputs, &started.tasks, false)
        .await
        .unwrap();
    let state = Arc::new(ServerState::new(config, Arc::new(chat), shared));
    strategy_registration::start(&state).await.unwrap();
    let row = serde_json::from_str(
        r#"{"model_id":"db-router","model_name":"late","model_info":{},
        "litellm_params":{"model":"auto_router/adaptive_router",
        "adaptive_router_config":{"available_models":["small"]}}}"#,
    )
    .unwrap();
    started
        .model_sync
        .deployment_sync
        .add_rows(vec![row])
        .await
        .unwrap();
    assert!(
        strategy_registration::strategy_snapshot(&state)
            .unwrap()
            .adaptive
            .entries
            .contains_key("late")
    );
    drop(state);
    run.stop().await;
}

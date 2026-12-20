use std::ptr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_server::proxy_logging::adapters::limiter::legacy::CLASS_NAME;
use betterlite_server_management::proxy_request_contracts::coordination_redis::BoolOrText;

use super::fakes::StartupStep;
use super::{Answer, BASE_CONFIG, Harness, Prepared, finish_run};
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

pub(crate) struct Handoff {
    pub(crate) startup: Result<Startup, LifespanError>,
    prepared: Prepared,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extra {
    Buffer,
    Usage,
    Database,
    Tracked,
    LegacyLimiter,
    LateFailure,
}

pub(crate) struct HandoffSetup<'setup> {
    pub(crate) config: &'setup str,
    pub(crate) environment: &'setup [(&'setup str, &'setup str)],
    pub(crate) extras: &'setup [Extra],
}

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

pub(crate) async fn start_handoff(setup: HandoffSetup<'_>) -> Handoff {
    let mut harness = Harness::new(BASE_CONFIG);
    for (key, value) in setup.environment {
        harness
            .environment
            .insert((*key).to_owned(), (*value).to_owned());
    }
    // os.environ references resolve at load, so the load sees the setup's environment
    let lookup = harness.environment.clone();
    harness.config = ConfigLoader { lookup }.load(setup.config).unwrap();
    if setup.extras.contains(&Extra::Buffer) {
        harness.startup.buffer_flag = Some(BoolOrText::Bool(true));
        harness.startup.buffer_redis = Answer::Yes;
    }
    if setup.extras.contains(&Extra::Usage) {
        harness.startup.usage_redis = Answer::Yes;
    }
    if setup.extras.contains(&Extra::Database) {
        harness.startup.database = Answer::Yes;
        harness
            .environment
            .insert("DATABASE_URL".to_owned(), "postgres://fixture".to_owned());
    }
    if setup.extras.contains(&Extra::LateFailure) {
        let mut failing = harness.startup.steps_that_fail.lock().unwrap();
        failing.push(StartupStep::PromptInjection);
    }
    harness.startup.track_worker_task = setup.extras.contains(&Extra::Tracked);
    let legacy = setup.extras.contains(&Extra::LegacyLimiter);
    harness
        .config
        .sections
        .proxy_hook_selection
        .legacy_rate_limiting = legacy;
    let mut prepared = harness.prepare();
    let startup = startup::start(&mut prepared.inputs).await;
    Handoff { startup, prepared }
}

impl Handoff {
    pub(crate) fn started(&self) -> &Started {
        &self.startup.as_ref().unwrap().started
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
        let Self { startup, prepared } = self;
        let started = startup.unwrap().started;
        let inputs = ShutdownInputs {
            steps: prepared.inputs.shutdown.as_ref(),
            python_hooks: prepared.inputs.python_hooks.as_ref(),
        };
        let stopped = shutdown::stop(inputs, started).await;
        finish_run(&prepared.recording, stopped).await.unwrap();
        prepared.log.entries()
    }

    pub(crate) async fn close(&self) {
        finish_run(&self.prepared.recording, Ok(())).await.unwrap();
    }
}

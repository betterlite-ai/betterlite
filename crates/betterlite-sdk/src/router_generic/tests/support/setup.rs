use super::*;
use crate::router_completion::tests::{NoMetadata, TestLookup};

pub(crate) fn harness() -> Harness {
    let fakes = fakes();
    let completion = completion(&fakes);
    let fallbacks = Arc::clone(&fakes.fallbacks);
    let deployments = Arc::clone(&fakes.deployments);
    let providers = Arc::clone(&fakes.providers);
    let endpoints = Arc::clone(&fakes.endpoints);
    let controls = Arc::clone(&fakes.controls);
    let refusal = Arc::clone(&fakes.refusal);
    let messages = Arc::clone(&fakes.messages);
    let entry = Arc::clone(&fakes.entry);
    let parts = RouterGenericParts {
        completion: completion.clone(),
        fallbacks,
        deployments,
        providers,
        endpoints,
        controls,
        refusal,
        messages,
        entry,
    };
    let router = RouterGeneric::new(parts.clone(), executors(&fakes))
        .expect("the executor names are unique");
    Harness {
        fakes,
        completion,
        router,
        parts,
    }
}

fn fakes() -> Fakes {
    let attempt = Arc::new(FakeMessagesAttempt {
        requests: Mutex::new(Vec::new()),
    });
    Fakes {
        routing: fake_routing(),
        stamps: fake_stamps(),
        clients: fake_clients(),
        compaction: fake_compaction(),
        fallbacks: fake_fallbacks(),
        deployments: Arc::new(FakeGenericDeployments {
            updates: Mutex::new(Vec::new()),
        }),
        providers: Arc::new(FakeProviders {
            provider: Mutex::new(Some(String::from("openai"))),
        }),
        endpoints: Arc::new(FakeEndpoints {
            rewrites: Mutex::new(Vec::new()),
        }),
        controls: Arc::new(FakeControls {
            calls: Mutex::new(Vec::new()),
        }),
        refusal: Arc::new(FakeRefusal {
            raises: Mutex::new(false),
            calls: Mutex::new(Vec::new()),
        }),
        messages: Arc::new(FakeMessages::default()),
        entry: Arc::new(FakeEntry {
            attempt: Arc::clone(&attempt),
            calls: Mutex::new(Vec::new()),
        }),
        attempt,
        executor: Arc::new(FakeExecutor {
            answer: Mutex::new(ExecutorAnswer::Json(json(r#"{"id":"video-1"}"#))),
            calls: Mutex::new(Vec::new()),
        }),
    }
}

fn fake_routing() -> Arc<FakeRouting> {
    Arc::new(FakeRouting {
        deployment: deployment(),
        selection_error: Mutex::new(None),
        check_error: Mutex::new(None),
        selections: Mutex::new(Vec::new()),
        specifics: Mutex::new(Vec::new()),
        sync_selections: Mutex::new(Vec::new()),
        checks: Mutex::new(Vec::new()),
        sync_checks: Mutex::new(VecDeque::new()),
        handles: Mutex::new(Vec::new()),
        callers: Mutex::new(Vec::new()),
    })
}

fn fake_stamps() -> Arc<FakeStamps> {
    Arc::new(FakeStamps {
        stamped: Mutex::new(Vec::new()),
        requests: Mutex::new(Vec::new()),
    })
}

fn fake_clients() -> Arc<FakeClients> {
    Arc::new(FakeClients {
        give_slot: AtomicBool::new(false),
        released: Arc::new(AtomicBool::new(false)),
        slot_requests: Mutex::new(Vec::new()),
    })
}

fn fake_compaction() -> Arc<FakeCompaction> {
    Arc::new(FakeCompaction {
        calls: Arc::new(Mutex::new(Vec::new())),
        fail_with: Arc::new(Mutex::new(None)),
        log: Arc::new(CompactionLog::default()),
    })
}

fn fake_fallbacks() -> Arc<FakeGenericFallbacks> {
    Arc::new(FakeGenericFallbacks {
        updates: Mutex::new(VecDeque::new()),
        runs: Mutex::new(Vec::new()),
        attempts: Mutex::new(Vec::new()),
        run_error: Mutex::new(None),
    })
}

fn completion(fakes: &Fakes) -> RouterCompletion {
    RouterCompletion {
        parts: Arc::new(completion_parts(fakes)),
        settings: Arc::new(settings()),
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    }
}

fn completion_parts(fakes: &Fakes) -> RouterCompletionParts {
    let routing = Arc::clone(&fakes.routing);
    let stamps = Arc::clone(&fakes.stamps);
    let compaction = Arc::clone(&fakes.compaction);
    let clients = Arc::clone(&fakes.clients);
    RouterCompletionParts {
        routing,
        api_base: Arc::new(TestLookup),
        stamps,
        fallbacks: Arc::new(Unused),
        helpers: Arc::new(Unused),
        streams: Arc::new(Unused),
        reasoning: Arc::new(Unused),
        compaction,
        scheduler: Arc::new(Unused),
        metrics: Arc::new(Unused),
        clients,
        prompts: Arc::new(Unused),
        silent: SilentExperiments {
            runtime: Handle::current(),
        },
        clock: Arc::new(FixedClock),
        metadata: Arc::new(NoMetadata),
        bridge: Arc::new(Unused),
        async_target: Arc::new(Unused),
        sync_target: Arc::new(Unused),
    }
}

fn executors(fakes: &Fakes) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    let executor_source = Arc::clone(&fakes.executor);
    let executor: Arc<dyn GenericCallExecutor> = executor_source;
    vec![(String::from(VIDEO), executor)]
}

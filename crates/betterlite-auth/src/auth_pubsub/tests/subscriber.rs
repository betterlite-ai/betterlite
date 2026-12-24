use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use betterlite_cache::dual_cache::DualCache;
use tokio::task::yield_now;
use tokio::time::timeout;

use crate::auth_pubsub::clock::{BackoffClock as _, TokioClock};
use crate::auth_pubsub::eviction::{CacheError, LocalEviction};
use crate::auth_pubsub::message::{Invalidation, encode};
use crate::auth_pubsub::subscriber::{
    BACKOFF_INITIAL, BACKOFF_MAX, CacheInvalidationSubscriber, POLL_TIMEOUT,
    Session as SubscriberSession,
};

use super::support::{
    CapturedEvent, CloseMode, Entry, FaultingMemory, Fixture, HEX_KEY, Probe, PublishMode,
    ScriptedClock, ScriptedEndpoint, Session as ScriptedSession, Step, capture, expiry, fixture,
    lock, memory, runtime, store, stored,
};

type TestedSubscriber =
    CacheInvalidationSubscriber<ScriptedEndpoint, ScriptedClock, DualCache<FaultingMemory>>;

fn endpoint(probe: &Arc<Probe>, sessions: Vec<ScriptedSession>) -> Arc<ScriptedEndpoint> {
    Arc::new(ScriptedEndpoint::new(
        Arc::clone(probe),
        sessions,
        PublishMode::Accept,
    ))
}

fn subscriber(
    endpoint: Arc<ScriptedEndpoint>,
    probe: &Arc<Probe>,
    fixture: &Fixture,
    additional: Vec<Arc<FaultingMemory>>,
    evictions: Vec<Arc<dyn LocalEviction>>,
) -> Arc<TestedSubscriber> {
    Arc::new(CacheInvalidationSubscriber {
        endpoint,
        clock: ScriptedClock::new(Arc::clone(probe)),
        user_cache: Arc::clone(&fixture.cache),
        additional,
        evictions,
        session: Mutex::new(SubscriberSession::default()),
    })
}

fn invalidation(cache_key: &str, new_value: Option<f64>, ttl: Option<f64>) -> Invalidation {
    Invalidation {
        cache_key: cache_key.to_owned(),
        new_value,
        ttl,
    }
}

fn warning(subject: &str, backoff_seconds: Option<f64>) -> CapturedEvent {
    CapturedEvent {
        level: "warn".to_owned(),
        subject: Some(subject.to_owned()),
        backoff_seconds,
    }
}

async fn wait_until<F>(mut condition: F)
where
    F: FnMut() -> bool,
{
    for _attempt in 0_u32..1_000_u32 {
        if condition() {
            return;
        }
        yield_now().await;
    }
    panic!("the subscriber never reached the expected state");
}

fn sleeps(probe: &Probe) -> Vec<Duration> {
    let mut slept = Vec::new();
    for entry in probe.events() {
        if let Entry::Sleep(duration) = entry {
            slept.push(duration);
        }
    }
    slept
}

#[test]
fn start_idempotent_stop_restart() {
    let runtime = runtime();
    let probe = Probe::new();
    let sessions = vec![
        ScriptedSession::Serving(vec![Step::Block]),
        ScriptedSession::Serving(vec![Step::Block]),
    ];
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture(),
        Vec::new(),
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.stop().await;
            assert!(
                probe.events().is_empty(),
                "stopping a subscriber that never started touches no redis"
            );
            subscriber.start();
            subscriber.start();
            wait_until(|| probe.count(&Entry::Subscribe) == 1).await;
            subscriber.stop().await;
            subscriber.start();
            wait_until(|| probe.count(&Entry::Subscribe) == 2).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        probe.events(),
        [
            Entry::Subscribe,
            Entry::Poll(POLL_TIMEOUT),
            Entry::Close,
            Entry::Subscribe,
            Entry::Poll(POLL_TIMEOUT),
            Entry::Close,
        ]
    );
    assert!(captured.is_empty());
}

#[test]
fn shutdown_closes_pubsub() {
    let runtime = runtime();
    let probe = Probe::new();
    let sessions = vec![ScriptedSession::Serving(vec![Step::Block])];
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture(),
        Vec::new(),
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| probe.count(&Entry::Subscribe) == 1).await;
            let stopped = timeout(Duration::from_secs(5), subscriber.stop()).await;
            assert!(
                stopped.is_ok(),
                "stop returns while the subscription is mid-poll"
            );
        });
    });
    assert_eq!(
        probe.events(),
        [Entry::Subscribe, Entry::Poll(POLL_TIMEOUT), Entry::Close]
    );
    assert!(captured.is_empty(), "a shutdown is not a redis failure");
}

#[test]
fn poll_timeout_and_empty() {
    let runtime = runtime();
    let probe = Probe::new();
    let key = "spend:team:1";
    let message = encode(&invalidation(key, Some(5.0_f64), Some(30.0_f64)));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Empty,
        Step::Empty,
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let additional = FaultingMemory::new(memory());
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&additional)],
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| stored(&additional, key) == Some(5.0_f64)).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        probe.events(),
        [
            Entry::Subscribe,
            Entry::Poll(POLL_TIMEOUT),
            Entry::Poll(POLL_TIMEOUT),
            Entry::Poll(POLL_TIMEOUT),
            Entry::Message,
            Entry::Poll(POLL_TIMEOUT),
            Entry::Close,
        ],
        "each read uses a one second timeout and an empty poll reads again"
    );
    assert_eq!(expiry(&additional, key), Some(1030.0_f64));
    assert!(captured.is_empty());
}

fn reconnect_sessions() -> Vec<ScriptedSession> {
    let mut sessions = vec![ScriptedSession::Failure; 6];
    sessions.push(ScriptedSession::Serving(vec![Step::Fail]));
    sessions.push(ScriptedSession::Serving(vec![Step::Block]));
    sessions
}

#[test]
fn reconnect_backoff_cap_reset() {
    let runtime = runtime();
    let probe = Probe::new();
    let sessions = reconnect_sessions();
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture(),
        Vec::new(),
        Vec::new(),
    );
    runtime.block_on(async {
        subscriber.start();
        wait_until(|| probe.count(&Entry::Subscribe) == 8).await;
        subscriber.stop().await;
    });
    assert_eq!(
        sleeps(&probe),
        [
            BACKOFF_INITIAL,
            Duration::from_secs(10),
            Duration::from_secs(20),
            Duration::from_secs(40),
            BACKOFF_MAX,
            BACKOFF_MAX,
            BACKOFF_INITIAL,
        ],
        "the pause doubles to sixty seconds and a successful subscribe resets it"
    );
    assert_eq!(
        probe.count(&Entry::Close),
        2,
        "a failed subscribe has no pubsub to close"
    );
}

#[test]
fn reconnect_warning_backoff_seconds() {
    let runtime = runtime();
    let probe = Probe::new();
    let sessions = reconnect_sessions();
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture(),
        Vec::new(),
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| probe.count(&Entry::Subscribe) == 8).await;
            subscriber.stop().await;
        });
    });
    let warned: Vec<Option<f64>> = captured
        .iter()
        .filter(|event| event.level == "warn")
        .map(|event| event.backoff_seconds)
        .collect();
    assert_eq!(
        warned,
        [
            Some(5.0_f64),
            Some(10.0_f64),
            Some(20.0_f64),
            Some(40.0_f64),
            Some(60.0_f64),
            Some(60.0_f64),
            Some(5.0_f64),
        ],
        "the warned backoff follows the pause and resets on a successful subscribe"
    );
}

#[test]
fn cancellation_no_backoff() {
    let runtime = runtime();
    let probe = Probe::new();
    let sessions = vec![ScriptedSession::Serving(vec![Step::Block])];
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture(),
        Vec::new(),
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| probe.count(&Entry::Subscribe) == 1).await;
            subscriber.stop().await;
        });
    });
    assert!(
        sleeps(&probe).is_empty(),
        "a cancelled subscriber never backs off"
    );
    assert!(captured.is_empty(), "a cancelled subscriber never warns");
    assert_eq!(probe.count(&Entry::Close), 1);
}

#[test]
fn close_failure_debug() {
    let runtime = runtime();
    let probe = Probe::new();
    let sessions = vec![
        ScriptedSession::Serving(vec![Step::Fail]),
        ScriptedSession::Serving(vec![Step::Block]),
    ];
    let endpoint = Arc::new(
        ScriptedEndpoint::new(Arc::clone(&probe), sessions, PublishMode::Accept)
            .with_close(CloseMode::Fail),
    );
    let subscriber = subscriber(endpoint, &probe, &fixture(), Vec::new(), Vec::new());
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| probe.count(&Entry::Subscribe) == 2).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(probe.count(&Entry::CloseFailed), 2);
    assert_eq!(
        captured,
        [
            CapturedEvent {
                level: "debug".to_owned(),
                subject: Some("the scripted close failed".to_owned()),
                backoff_seconds: None,
            },
            warning("the scripted consume failed", Some(5.0_f64)),
            CapturedEvent {
                level: "debug".to_owned(),
                subject: Some("the scripted close failed".to_owned()),
                backoff_seconds: None,
            },
        ],
        "a close failure is debug-only and never replaces the consume failure"
    );
}

#[test]
fn set_additional_only() {
    let runtime = runtime();
    let probe = Probe::new();
    let key = "spend:team:1";
    let message = encode(&invalidation(key, Some(7.5_f64), Some(30.0_f64)));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let extra_one = FaultingMemory::new(memory());
    let extra_two = FaultingMemory::new(memory());
    store(&*fixture.ordinary, key, 1.0_f64);
    store(&*extra_one, key, 1.0_f64);
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&extra_one), Arc::clone(&extra_two)],
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| stored(&extra_two, key) == Some(7.5_f64)).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        stored(&fixture.ordinary, key),
        Some(1.0_f64),
        "a set never writes the primary user cache"
    );
    assert_eq!(stored(&extra_one, key), Some(7.5_f64));
    // an unexpired entry keeps its expiry; a fresh key takes the message ttl
    assert_eq!(expiry(&extra_one, key), Some(1600.0_f64));
    assert_eq!(stored(&extra_two, key), Some(7.5_f64));
    assert_eq!(expiry(&extra_two, key), Some(1030.0_f64));
    assert!(captured.is_empty());
    assert_eq!(probe.publishes(), 0, "a consumed set is not republished");
}

#[test]
fn delete_all_local_only() {
    let runtime = runtime();
    let probe = Probe::new();
    let message = encode(&invalidation(HEX_KEY, None, None));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let extra = FaultingMemory::new(memory());
    store(&*fixture.key_objects, HEX_KEY, 2.0_f64);
    store(&*fixture.ordinary, HEX_KEY, 3.0_f64);
    store(&*extra, HEX_KEY, 4.0_f64);
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&extra)],
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| stored(&extra, HEX_KEY).is_none()).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        stored(&fixture.key_objects, HEX_KEY),
        None,
        "the primary cache is the partition in_memory_cache_for selects"
    );
    assert_eq!(
        stored(&fixture.ordinary, HEX_KEY),
        Some(3.0_f64),
        "the other primary partition keeps its entry"
    );
    assert!(captured.is_empty());
    assert_eq!(probe.publishes(), 0, "a consumed delete is not republished");
}

#[test]
fn nonfinite_counter_dropped() {
    let runtime = runtime();
    let probe = Probe::new();
    let key = "spend:team:nonfinite";
    let message = encode(&invalidation(key, Some(f64::INFINITY), Some(30.0_f64)));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let extra = FaultingMemory::new(memory());
    store(&*fixture.ordinary, key, 2.0_f64);
    store(&*extra, key, 4.0_f64);
    let seeded_expiry = expiry(&extra, key);
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&extra)],
        Vec::new(),
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| probe.count(&Entry::Poll(POLL_TIMEOUT)) == 2).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        stored(&extra, key),
        Some(4.0_f64),
        "a nonfinite counter never lands in an additional cache"
    );
    assert_eq!(
        expiry(&extra, key),
        seeded_expiry,
        "a dropped counter leaves the stored expiry alone"
    );
    assert_eq!(stored(&fixture.ordinary, key), Some(2.0_f64));
    assert_eq!(captured, [warning(key, None)]);
}

#[test]
fn tokio_clock_sleeps() {
    let runtime = runtime();
    let clock = TokioClock;
    let started = Instant::now();
    runtime.block_on(clock.sleep(Duration::from_millis(40)));
    assert!(
        started.elapsed() >= Duration::from_millis(20),
        "the tokio clock really waits"
    );
}

#[derive(Debug, PartialEq)]
struct Seen {
    cache_key: String,
    new_value: Option<f64>,
    user_entry: Option<f64>,
    additional_entry: Option<f64>,
}

// what the user cache and the additional cache held for the key when the eviction ran
struct RecordingEviction {
    user: Arc<FaultingMemory>,
    additional: Arc<FaultingMemory>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl LocalEviction for RecordingEviction {
    fn apply(&self, invalidation: Invalidation) -> Result<(), CacheError> {
        let user_entry = stored(&self.user, &invalidation.cache_key);
        let additional_entry = stored(&self.additional, &invalidation.cache_key);
        lock(&self.seen).push(Seen {
            cache_key: invalidation.cache_key,
            new_value: invalidation.new_value,
            user_entry,
            additional_entry,
        });
        Ok(())
    }
}

fn recording(
    user: &Arc<FaultingMemory>,
    additional: &Arc<FaultingMemory>,
    seen: &Arc<Mutex<Vec<Seen>>>,
) -> Arc<dyn LocalEviction> {
    Arc::new(RecordingEviction {
        user: Arc::clone(user),
        additional: Arc::clone(additional),
        seen: Arc::clone(seen),
    })
}

#[test]
fn evictions_run_after_the_additional_caches_on_a_delete() {
    let runtime = runtime();
    let probe = Probe::new();
    let message = encode(&invalidation(HEX_KEY, None, None));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let extra = FaultingMemory::new(memory());
    store(&*fixture.key_objects, HEX_KEY, 2.0_f64);
    store(&*extra, HEX_KEY, 4.0_f64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&extra)],
        vec![recording(&fixture.key_objects, &extra, &seen)],
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| !lock(&seen).is_empty()).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        *lock(&seen),
        [Seen {
            cache_key: HEX_KEY.to_owned(),
            new_value: None,
            user_entry: None,
            additional_entry: None,
        }],
        "the eviction runs once, after the user cache and every additional cache dropped the key"
    );
    assert!(captured.is_empty());
}

#[test]
fn evictions_run_on_a_value_message() {
    let runtime = runtime();
    let probe = Probe::new();
    let key = "spend:team:1";
    let message = encode(&invalidation(key, Some(7.5_f64), Some(30.0_f64)));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let extra = FaultingMemory::new(memory());
    store(&*fixture.ordinary, key, 1.0_f64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&extra)],
        vec![
            recording(&fixture.ordinary, &extra, &seen),
            recording(&fixture.ordinary, &extra, &seen),
        ],
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| lock(&seen).len() == 2).await;
            subscriber.stop().await;
        });
    });
    let expected = Seen {
        cache_key: key.to_owned(),
        new_value: Some(7.5_f64),
        user_entry: Some(1.0_f64),
        additional_entry: Some(7.5_f64),
    };
    assert_eq!(
        lock(&seen).first(),
        Some(&expected),
        "each eviction runs after the additional caches took the value"
    );
    assert_eq!(lock(&seen).get(1), Some(&expected));
    assert!(captured.is_empty());
}

// LiteLLM writes even a nonfinite number over the BYOK entry, so the eviction still runs
#[test]
fn evictions_run_on_a_nonfinite_value() {
    let runtime = runtime();
    let probe = Probe::new();
    let key = "mcp_byok_credential:user-1:server-1";
    let message = encode(&invalidation(key, Some(f64::INFINITY), None));
    let sessions = vec![ScriptedSession::Serving(vec![
        Step::Message(message.into_bytes()),
        Step::Block,
    ])];
    let fixture = fixture();
    let extra = FaultingMemory::new(memory());
    store(&*extra, key, 4.0_f64);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscriber = subscriber(
        endpoint(&probe, sessions),
        &probe,
        &fixture,
        vec![Arc::clone(&extra)],
        vec![recording(&fixture.ordinary, &extra, &seen)],
    );
    let ((), captured) = capture(|| {
        runtime.block_on(async {
            subscriber.start();
            wait_until(|| !lock(&seen).is_empty()).await;
            subscriber.stop().await;
        });
    });
    assert_eq!(
        *lock(&seen),
        [Seen {
            cache_key: key.to_owned(),
            new_value: Some(f64::INFINITY),
            user_entry: None,
            additional_entry: Some(4.0_f64),
        }],
        "the counter keeps its entry while the eviction still drops its own"
    );
    assert_eq!(captured, [warning(key, None)]);
}

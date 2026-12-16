#![cfg(test)]

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, ThreadId};

use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::verbose::VerboseConsole;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

use super::super::console::{BoundedVerboseConsole, MAX_PENDING_VERBOSE_LINES};
use super::support::{
    admit, assert_rate_limit_rejection, auth, exception, fixture, fixture_with_set_verbose,
    flush_tasks, hashed_key, minute_counter, read_counter, request, system_fixture,
};

struct GatedConsole {
    gate: Arc<(Mutex<bool>, Condvar)>,
    threads: Mutex<Vec<ThreadId>>,
}

impl VerboseConsole for GatedConsole {
    fn print_line(&self, _statement: &str) -> bool {
        let (gate, ready) = self.gate.as_ref();
        let mut released = gate.lock().unwrap_or_else(PoisonError::into_inner);
        self.threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(thread::current().id());
        while !*released {
            released = ready.wait(released).unwrap_or_else(PoisonError::into_inner);
        }
        drop(released);
        true
    }
}

#[tokio::test]
async fn legacy_verbose_console_prints_only_when_enabled() {
    let quiet = fixture_with_set_verbose(false);
    let loud = fixture_with_set_verbose(true);
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let mut quiet_data = request(r#"{"model":"gpt-test"}"#);
    admit(&quiet.limiter, &auth, &mut quiet_data)
        .await
        .expect("the quiet call admits");
    let mut loud_data = request(r#"{"model":"gpt-test"}"#);
    admit(&loud.limiter, &auth, &mut loud_data)
        .await
        .expect("the loud call admits");
    flush_tasks(&quiet.tasks).await;
    flush_tasks(&loud.tasks).await;
    assert!(quiet.console.lines().is_empty());
    let printed = loud.console.lines();
    assert!(printed.contains(&String::from("Inside Max Parallel Request Pre-Call Hook")));
}

#[tokio::test]
async fn legacy_fixed_clock_keys_counters_and_retry_after() {
    let fixture = fixture();
    let handler = &fixture.limiter.handler.admission.handler;
    assert_eq!(handler.precise_minute(), "2026-01-02-03-04");
    assert_eq!(handler.time_to_next_minute().to_bits(), 54.5_f64.to_bits());
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let key = format!("{hash}::2026-01-02-03-04::request_count");
    assert_eq!(
        read_counter(&fixture.limiter, &key).await,
        Some(minute_counter(1, 0, 1))
    );
    let refused = admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect_err("the second call is refused");
    let exception = exception(refused);
    assert_eq!(
        exception.headers.get("retry-after").map(String::as_str),
        Some("54.5")
    );
}

#[tokio::test]
async fn legacy_production_builder_uses_system_ports() {
    let fixture = system_fixture(false);
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":0}"#);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    let refused = admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect_err("the system port limiter refuses a zero limit");
    assert_rate_limit_rejection(refused);
    flush_tasks(&fixture.tasks).await;
}

#[tokio::test]
async fn legacy_bounded_verbose_console_offloads_writes_and_caps_pending_lines() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let console = Arc::new(GatedConsole {
        gate: Arc::clone(&gate),
        threads: Mutex::new(Vec::new()),
    });
    let tasks = Arc::new(TaskTracker::new());
    let bounded = BoundedVerboseConsole {
        console: Arc::clone(&console),
        tasks: Arc::clone(&tasks),
        pending: Arc::new(Semaphore::new(MAX_PENDING_VERBOSE_LINES)),
    };
    let async_thread = thread::current().id();
    let accepted =
        (0..MAX_PENDING_VERBOSE_LINES).all(|index| bounded.print_line(&format!("line-{index}")));
    assert!(accepted);
    assert!(!bounded.print_line("line-overflow"));
    let (mutex, ready) = gate.as_ref();
    let mut released = mutex.lock().unwrap_or_else(PoisonError::into_inner);
    *released = true;
    drop(released);
    ready.notify_all();
    flush_tasks(&tasks).await;
    let printed = console
        .threads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(printed.len(), MAX_PENDING_VERBOSE_LINES);
    assert!(printed.iter().all(|printed_on| printed_on != &async_thread));
    tasks.close();
    assert!(!bounded.print_line("line-after-close"));
    tasks.reopen();
}

use std::thread;
use std::time::{Duration, Instant};

use super::{BrowserFlowError, Response};
use crate::OracleError;
use crate::case::browser_flow::until::Until;

const INTERVAL: Duration = Duration::from_millis(100);

type Answer = (Response, Vec<(String, String)>);

pub(super) fn poll<F>(
    index: usize,
    gateway: &str,
    condition: &Until,
    send: F,
) -> Result<Answer, OracleError>
where
    F: Fn() -> Result<Answer, OracleError>,
{
    let timeout = Duration::from_millis(condition.timeout_ms);
    let started = Instant::now();
    let mut missing = condition
        .present
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    while started.elapsed() < timeout {
        let result = send();
        if started.elapsed() >= timeout {
            break;
        }
        let (response, headers) = result?;
        missing.clear();
        for pointer in &condition.present {
            if response.body.pointer(pointer).is_none() {
                missing.push(pointer);
            }
        }
        if missing.is_empty() {
            return Ok((response, headers));
        }
        wait_for_retry(timeout.saturating_sub(started.elapsed()));
    }
    Err(OracleError::from(BrowserFlowError::PollTimeout {
        index,
        gateway: gateway.to_owned(),
        missing: missing.join(", "),
    }))
}

fn wait_for_retry(remaining: Duration) {
    let delay = INTERVAL.min(remaining);
    let waiting = Instant::now();
    while waiting.elapsed() < delay {
        thread::park_timeout(delay.saturating_sub(waiting.elapsed()));
    }
}

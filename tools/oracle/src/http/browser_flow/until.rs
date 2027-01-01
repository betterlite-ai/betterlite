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
    let mut missing: Vec<&str> = Vec::new();
    loop {
        let (response, headers) = send()?;
        missing.clear();
        for pointer in &condition.present {
            if response.body.pointer(pointer).is_none() {
                missing.push(pointer);
            }
        }
        if missing.is_empty() {
            return Ok((response, headers));
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(INTERVAL.min(remaining));
    }
    Err(OracleError::from(BrowserFlowError::PollTimeout {
        index,
        gateway: gateway.to_owned(),
        missing: missing.join(", "),
    }))
}

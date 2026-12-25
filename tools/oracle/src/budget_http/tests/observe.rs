use std::thread;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::Value;

use super::peers::{BudgetPeers, Peer};
use crate::case::Request;
use crate::http;
use crate::model_insights_http::dataset::query;

// a transition gets at most 30 s, a held state three seconds, and both are looked at every 100 ms
const TRANSITION: Duration = Duration::from_secs(30);
const STEP: Duration = Duration::from_millis(100);
const TWO_TICKS: Duration = Duration::from_secs(3);

// every probe only reads: a GET, a SELECT or an admin GET, so no observation repairs what it watches
#[derive(Debug)]
pub(super) enum Probe<'input> {
    Counter(&'input str),
    Column(&'input str),
    Answer(&'input Request, &'input str),
}

// Until waits for the state to arrive, Throughout requires it on every look past two scheduler ticks
#[derive(Debug, Clone, Copy)]
pub(super) enum Watch {
    Until,
    Throughout,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Want {
    Spent,
    Cleared,
    Settled(Decimal),
}

impl Probe<'_> {
    fn read(&self, peers: &BudgetPeers, peer: &Peer) -> Option<Decimal> {
        let text = match self {
            Self::Counter(key) => peer.counter(key),
            Self::Column(sql) => query(&peer.database, sql)
                .unwrap()
                .into_iter()
                .flatten()
                .next(),
            Self::Answer(request, pointer) => {
                let answer = http::send(&peers.client, &peer.gateway.base_url, request).unwrap();
                answer
                    .body
                    .pointer(pointer)
                    .filter(|value| value.is_number())
                    .map(Value::to_string)
            }
        }?;
        Some(amount(&text))
    }
}

impl Want {
    fn holds(self, value: Option<Decimal>) -> bool {
        match self {
            Self::Spent => value.is_some_and(|spent| !spent.is_zero()),
            Self::Cleared => value.is_none_or(|spent| spent.is_zero()),
            Self::Settled(expected) => value == Some(expected),
        }
    }
}

// Python and Redis may print a float in exponent form, Postgres and Rust print plain digits
pub(super) fn amount(text: &str) -> Decimal {
    if text.contains(['e', 'E']) {
        Decimal::from_scientific(text).unwrap()
    } else {
        Decimal::from_str_exact(text).unwrap()
    }
}

// both peers are read on every look, and a failure shows what each one held last
pub(super) fn observe(peers: &BudgetPeers, probe: &Probe<'_>, want: Want, watch: Watch) {
    let period = match watch {
        Watch::Until => TRANSITION,
        Watch::Throughout => TWO_TICKS,
    };
    let deadline = Instant::now().checked_add(period).unwrap();
    loop {
        let seen = [&peers.litellm, &peers.betterlite].map(|peer| probe.read(peers, peer));
        let reached = seen.iter().all(|value| want.holds(*value));
        let open = Instant::now() < deadline;
        let (finished, failed) = match watch {
            Watch::Until => (reached, !(reached || open)),
            Watch::Throughout => (!open, !reached),
        };
        let [litellm, betterlite] = seen;
        assert!(
            !failed,
            "{probe:?} {watch:?} {want:?} failed after {period:?}: litellm {litellm:?}, betterlite {betterlite:?}\n{}",
            peers.transcripts()
        );
        if finished {
            return;
        }
        thread::park_timeout(STEP);
    }
}

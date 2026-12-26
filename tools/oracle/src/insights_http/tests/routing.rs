use std::slice;
use std::time::{Duration, Instant};

use http::StatusCode;
use tokio::time;

use crate::insights_http::origin::{Endpoint, Reply};
use crate::insights_http::tests::peers::{
    BOTH, CANDIDATE, CANDIDATE_KEY, CURRENT_KEY, CachePeers, Call, TOTAL, counts, json_replies,
};

// the heuristic scores the script's short prompt SIMPLE, so each marker classifies it to cache-current
const CLASSIFIED: &str = "cache-router";
const AWARE: &str = "cache-router-aware";
const DEADLINE: &str = "cache-router-deadline";
// the two arms count at once, so every count answers the same total and no arrival order hands one arm the other's numbers
const ARM_COUNTS: [u32; 4] = [TOTAL; 4];
// far past the 50 ms budget, and longer than both peers together take to route and answer
const HOLD: Duration = Duration::from_secs(10);
// a held count whose caller stayed connected is answered once its hold ends, so this wait outlasts every hold
const OUTLAST: Duration = Duration::from_secs(11);

// the newest Messages request each peer sent upstream carried this deployment's provider key
fn assert_routed(peers: &CachePeers, key: &str) {
    for peer in BOTH {
        let calls = peers.calls(peer);
        let routed = calls
            .iter()
            .rev()
            .find(|call| call.endpoint == Endpoint::Messages);
        let sent = routed.map(|call| call.headers["x-api-key"].to_str().unwrap());
        assert_eq!(sent, Some(key), "peer {peer}\n{}", peers.captures());
    }
}

// each peer's count requests after its first `before` recorded calls: their provider keys in key order, and how many were answered
fn counted_since(peers: &CachePeers, before: [usize; 2]) -> [(Vec<String>, usize); 2] {
    BOTH.map(|peer| {
        let calls = peers.calls(peer);
        let counted: Vec<&Call> = calls[before[peer]..]
            .iter()
            .filter(|call| call.endpoint == Endpoint::CountTokens)
            .collect();
        let answered = counted.iter().filter(|call| call.answered).count();
        let mut keys: Vec<String> = counted
            .iter()
            .map(|call| call.headers["x-api-key"].to_str().unwrap().to_owned())
            .collect();
        keys.sort_unstable();
        (keys, answered)
    })
}

#[test]
fn warm_alternative_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    // a read-only hit leaves no evidence, so the current deployment stays cold and its arm prices a full write
    let read = json_replies(StatusCode::OK, slice::from_ref(&peers.script.read));
    peers.queue(&BOTH, Endpoint::Messages, &read);
    peers.compared(&peers.message(CLASSIFIED, false));
    assert_routed(&peers, CURRENT_KEY);
    peers.warm("cache-candidate", CANDIDATE);
    let before = BOTH.map(|peer| peers.calls(peer).len());
    peers.queue(&BOTH, Endpoint::CountTokens, &counts(&ARM_COUNTS));
    peers.queue(&BOTH, Endpoint::Messages, &read);
    peers.compared(&peers.message(AWARE, false));
    assert_routed(&peers, CANDIDATE_KEY);
    let both_arms = [CANDIDATE_KEY, CANDIDATE_KEY, CURRENT_KEY, CURRENT_KEY].map(str::to_owned);
    let expected = (Vec::from(both_arms), 4_usize);
    assert_eq!(
        counted_since(&peers, before),
        [expected.clone(), expected],
        "{}",
        peers.captures()
    );
    peers.close();
}

#[test]
fn no_warm_alternative_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    let read = json_replies(StatusCode::OK, slice::from_ref(&peers.script.read));
    peers.queue(&BOTH, Endpoint::Messages, &read);
    peers.compared(&peers.message(AWARE, false));
    assert_routed(&peers, CURRENT_KEY);
    let uncounted = (Vec::new(), 0_usize);
    assert_eq!(
        counted_since(&peers, [0, 0]),
        [uncounted.clone(), uncounted],
        "{}",
        peers.captures()
    );
    peers.close();
}

#[test]
fn deadline_keeps_classified_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    peers.warm("cache-candidate", CANDIDATE);
    let before = BOTH.map(|peer| peers.calls(peer).len());
    let held: Vec<Reply> = counts(&ARM_COUNTS)
        .into_iter()
        .map(|reply| Reply {
            delay: HOLD,
            ..reply
        })
        .collect();
    peers.queue(&BOTH, Endpoint::CountTokens, &held);
    let read = json_replies(StatusCode::OK, slice::from_ref(&peers.script.read));
    peers.queue(&BOTH, Endpoint::Messages, &read);
    let started = Instant::now();
    peers.compared(&peers.message(DEADLINE, false));
    let elapsed = started.elapsed();
    // a peer that waited for its counts would answer only after the hold
    assert!(elapsed < HOLD, "{elapsed:?}");
    assert_routed(&peers, CURRENT_KEY);
    peers.runtime.block_on(async { time::sleep(OUTLAST).await });
    let answered = counted_since(&peers, before).map(|(_keys, answered)| answered);
    assert_eq!(answered, [0_usize; 2], "{}", peers.captures());
    peers.close();
}

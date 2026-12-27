use rstest::rstest;

use super::observe::{Probe, Want, Watch, amount, observe};
use super::peers::{BudgetPeers, Setup};
use super::{
    CHAT_REDIS, COST, ERROR_TEXT, KEY_CLOCKS, KEY_COUNTER, KEY_SPEND, REQUESTS, Requests, SERVED,
    compared,
};

mod unbound;

const CHAT_MEMORY: &str = include_str!("../../../fixtures/budget-lifecycle/chat-memory.yaml");
const REFUSED: &str = include_str!("../../../fixtures/budget-lifecycle/refused.yaml");
// a positive cap far above one completion, so the reservation fits and settles to the real cost
const KEY_BUDGET: &str =
    "UPDATE \"LiteLLM_VerificationToken\" SET max_budget = 1 WHERE user_id = 'budget-owner'";

// both reservation tests boot the seeded key with a positive cap far above one completion
fn booted(config: &str, answers: &str) -> Option<(BudgetPeers, Requests)> {
    let setup = Setup {
        config,
        answers,
        columns: &[KEY_BUDGET],
        counters: &[],
    };
    let peers = BudgetPeers::start(&setup)?;
    Some((peers, serde_saphyr::from_str(REQUESTS).unwrap()))
}

// settled means the counter and the key row hold exactly one completion's cost: never the reservation, zero or twice the cost
fn settled(peers: &BudgetPeers, requests: &Requests) {
    let cost = amount(COST);
    // without Redis the counter lives inside each gateway, so only the key row can be watched
    if peers.litellm.redis.is_some() {
        observe(
            peers,
            &Probe::Counter(KEY_COUNTER),
            Want::Settled(cost),
            Watch::Until,
        );
    }
    observe(
        peers,
        &Probe::Column(KEY_SPEND),
        Want::Settled(cost),
        Watch::Until,
    );
    compared(peers, &requests.key_info, &KEY_CLOCKS);
}

#[rstest]
#[case::redis(CHAT_REDIS)]
#[case::memory(CHAT_MEMORY)]
fn reservation_success_http(#[case] config: &str) {
    let Some((peers, requests)) = booted(config, SERVED) else {
        return;
    };
    let [served, _] = compared(&peers, &requests.chat, &[]);
    assert_eq!(served.status, 200);
    settled(&peers, &requests);
    // the settled reservation leaves the key its headroom, so the same call is served again
    let [again, _] = compared(&peers, &requests.chat, &[]);
    assert_eq!((again.status, peers.calls()), (200, [2, 2]));
    peers.close().unwrap();
}

#[rstest]
#[case::redis(CHAT_REDIS)]
#[case::memory(CHAT_MEMORY)]
fn reservation_failure_http(#[case] config: &str) {
    let Some((peers, requests)) = booted(config, REFUSED) else {
        return;
    };
    let [refused, _] = compared(&peers, &requests.chat, &ERROR_TEXT);
    assert_eq!((refused.status, peers.calls()), (400, [1, 1]));
    // the release layer releases before it answers, so a failed call leaves nothing on the counter or the row
    observe(
        &peers,
        &Probe::Counter(KEY_COUNTER),
        Want::Cleared,
        Watch::Until,
    );
    observe(
        &peers,
        &Probe::Column(KEY_SPEND),
        Want::Cleared,
        Watch::Until,
    );
    let [served, _] = compared(&peers, &requests.chat, &[]);
    assert_eq!(served.status, 200);
    settled(&peers, &requests);
    peers.close().unwrap();
}

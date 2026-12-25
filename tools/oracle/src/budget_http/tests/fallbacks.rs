use super::peers::{BudgetPeers, Setup};
use super::{ERROR_TEXT, REQUESTS, Requests, compared};
use crate::case::Compare;
use crate::compare::compare;

const FALLBACK: &str = include_str!("../../../fixtures/budget-lifecycle/fallback.yaml");
const FALLBACK_OPEN: &str = include_str!("../../../fixtures/budget-lifecycle/fallback-open.yaml");
const FAILOVER: &str = include_str!("../../../fixtures/budget-lifecycle/failover.yaml");
// the key has already spent its whole cap, so only a zero-priced model passes auth
const EXHAUSTED: &str = "UPDATE \"LiteLLM_VerificationToken\" SET max_budget = 0.5, spend = 0.5 WHERE user_id = 'budget-owner'";

#[test]
fn fallback_paid_target_http() {
    let setup = Setup {
        config: FALLBACK,
        answers: FAILOVER,
        columns: &[EXHAUSTED],
        counters: &[],
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    let [failed, _] = compared(&peers, &requests.free_chat, &ERROR_TEXT);
    assert_eq!(failed.status, 500);
    // the free primary was called once, and the spent key never reached its paid fallback
    assert_eq!(peers.calls(), [1, 1]);
    peers.close().unwrap();
}

#[test]
fn fallback_policy_disabled_http() {
    let setup = Setup {
        config: FALLBACK_OPEN,
        answers: FAILOVER,
        columns: &[EXHAUSTED],
        counters: &[],
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    let [served, betterlite] = compared(&peers, &requests.free_chat, &[]);
    assert_eq!(served.status, 200);
    let transcripts = [&peers.litellm, &peers.betterlite].map(|peer| peer.provider_requests());
    let [litellm_calls, betterlite_calls] = &transcripts;
    assert_eq!(litellm_calls.len(), 2);
    let rules = Compare {
        headers: Vec::new(),
        headers_present: Vec::new(),
        upstream_headers: vec!["authorization".to_owned(), "content-type".to_owned()],
        ignore: Vec::new(),
        contracts: None,
    };
    if let Err(found) = compare(
        &served,
        &betterlite,
        litellm_calls,
        betterlite_calls,
        &rules,
    ) {
        panic!(
            "the provider transcripts differ: {} at {}\n{}",
            found.message,
            found.pointer,
            peers.transcripts()
        );
    }
    peers.close().unwrap();
}

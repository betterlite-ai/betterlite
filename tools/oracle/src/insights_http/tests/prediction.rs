use http::StatusCode;
use rstest::rstest;
use serde::Serialize;
use serde_json::Value;

use super::peers::{
    BOTH, CANDIDATE, CANDIDATE_KEY, CURRENT, CURRENT_KEY, CachePeers, PREFIX, TOTAL, TWO_ARMS,
    counts, json_replies,
};
use crate::insights_http::origin::Endpoint;

mod observed;

// the cold and warm buckets of a 5000-token body with a 4096-token prefix: uncached, read, 5-minute write, 1-hour write
const COLD_BUCKETS: [[u32; 4]; 2] = [[904, 0, 4096, 0], [904, 4096, 0, 0]];
// counts under the 1024-token minimum the pinned model map gives this model through its default
const SHORT_TOTAL: u32 = 1000;
const SHORT_PREFIX: u32 = 900;
// under the minimum nothing is cached, so cold and warm both bill every counted token as uncached input
const SHORT_BUCKETS: [[u32; 4]; 2] = [[SHORT_TOTAL, 0, 0, 0]; 2];

#[derive(Serialize)]
struct Buckets {
    #[serde(rename = "uncached_input_tokens")]
    uncached: u32,
    #[serde(rename = "cache_read_input_tokens")]
    read: u32,
    #[serde(rename = "cache_creation_5m_input_tokens")]
    five_minutes: u32,
    #[serde(rename = "cache_creation_1h_input_tokens")]
    one_hour: u32,
}

#[derive(Clone, Copy)]
enum Failure {
    ProviderError,
    PrefixExceedsTotal,
}

// a counted arm with no evidence: its state and reason, the estimate equal to cold, and the priced cold and warm buckets
fn assert_priced(arm: &Value, state: &str, reason: &str, buckets: [[u32; 4]; 2]) {
    assert_eq!(arm["cache_state"], state, "{arm}");
    assert_eq!(arm["reason"], reason, "{arm}");
    assert_eq!(arm["token_count_source"], "anthropic_count_tokens", "{arm}");
    assert!(arm["evidence"].is_null(), "{arm}");
    assert_eq!(arm["estimate"], arm["cold"], "{arm}");
    for (scenario, [uncached, read, five_minutes, one_hour]) in
        ["cold", "warm"].into_iter().zip(buckets)
    {
        let expected = serde_json::to_value(Buckets {
            uncached,
            read,
            five_minutes,
            one_hour,
        })
        .unwrap();
        assert_eq!(arm[scenario]["tokens"], expected, "{arm}");
        assert!(arm[scenario]["input_cost"].is_number(), "{arm}");
    }
}

fn assert_unavailable(answer: &Value) {
    for arm in [&answer["stay"], &answer["switch"]] {
        assert_eq!(arm["cache_state"], "unknown", "{answer}");
        assert_eq!(arm["reason"], "token_count_unavailable", "{answer}");
        for scenario in ["estimate", "cold", "warm", "evidence"] {
            assert!(arm[scenario].is_null(), "{answer}");
        }
    }
    assert!(answer["switch_delta"].is_null(), "{answer}");
    assert!(answer["cache_rebuild_penalty"].is_null(), "{answer}");
}

// each count request carries its deployment's key, the default version and the native model, and never max_tokens
fn assert_counted(peers: &CachePeers, keys: &[&str]) {
    for peer in BOTH {
        let calls = peers.calls(peer);
        let sent: Vec<&str> = calls
            .iter()
            .map(|call| call.headers["x-api-key"].to_str().unwrap())
            .collect();
        assert_eq!(sent, keys, "peer {peer}\n{}", peers.captures());
        for call in &calls {
            assert_eq!(call.endpoint, Endpoint::CountTokens);
            assert_eq!(call.headers["anthropic-version"], "2023-06-01");
            assert_eq!(call.body["model"], "claude-sonnet-4-20250514");
            assert!(call.body.get("max_tokens").is_none(), "{}", call.body);
        }
    }
}

#[test]
fn cold_comparison_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    peers.queue(&BOTH, Endpoint::CountTokens, &counts(&TWO_ARMS));
    let [litellm, _] = peers.compared(&peers.predict(CURRENT, CANDIDATE));
    let answer = &litellm.body;
    let cold = "no_compatible_observation";
    assert_priced(&answer["stay"], "unknown", cold, COLD_BUCKETS);
    assert_priced(&answer["switch"], "unknown", cold, COLD_BUCKETS);
    assert!(answer["switch_delta"].is_number(), "{answer}");
    assert!(answer["cache_rebuild_penalty"].is_number(), "{answer}");
    assert_eq!(
        answer["pricing_basis"],
        "input_before_discounts_and_margins"
    );
    assert_eq!(answer["cache_guarantee"], false);
    let keys = [CURRENT_KEY, CURRENT_KEY, CANDIDATE_KEY, CANDIDATE_KEY];
    assert_counted(&peers, &keys);
    peers.close();
}

#[test]
fn same_deployment_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    peers.queue(&BOTH, Endpoint::CountTokens, &counts(&[TOTAL, PREFIX]));
    let [litellm, _] = peers.compared(&peers.predict(CURRENT, CURRENT));
    let answer = &litellm.body;
    assert_priced(
        &answer["stay"],
        "unknown",
        "no_compatible_observation",
        COLD_BUCKETS,
    );
    assert_eq!(answer["stay"], answer["switch"], "{answer}");
    assert_counted(&peers, &[CURRENT_KEY, CURRENT_KEY]);
    peers.close();
}

#[rstest]
#[case::provider_error(Failure::ProviderError)]
#[case::prefix_exceeds_total(Failure::PrefixExceedsTotal)]
fn count_failures_http(#[case] failure: Failure) {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    let script = match failure {
        Failure::ProviderError => json_replies(
            StatusCode::INTERNAL_SERVER_ERROR,
            &vec![peers.script.failure.clone(); 4],
        ),
        Failure::PrefixExceedsTotal => counts(&[PREFIX, TOTAL, PREFIX, TOTAL]),
    };
    peers.queue(&BOTH, Endpoint::CountTokens, &script);
    let [litellm, _] = peers.compared(&peers.predict(CURRENT, CANDIDATE));
    assert_eq!(litellm.status, 200, "{}", litellm.body);
    assert_unavailable(&litellm.body);
    peers.close();
}

#[test]
fn below_minimum_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    let script = counts(&[SHORT_TOTAL, SHORT_PREFIX, SHORT_TOTAL, SHORT_PREFIX]);
    peers.queue(&BOTH, Endpoint::CountTokens, &script);
    let [litellm, _] = peers.compared(&peers.predict(CURRENT, CANDIDATE));
    let short = "below_cache_minimum";
    assert_priced(&litellm.body["stay"], "disabled", short, SHORT_BUCKETS);
    assert_priced(&litellm.body["switch"], "disabled", short, SHORT_BUCKETS);
    peers.close();
}

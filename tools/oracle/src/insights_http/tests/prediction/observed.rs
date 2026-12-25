use std::slice;

use bytes::Bytes;
use http::StatusCode;
use rstest::rstest;
use serde_json::Value;

use crate::insights_http::origin::{Endpoint, Reply};
use crate::insights_http::tests::peers::{
    BOTH, CANDIDATE, CURRENT, CachePeers, PREFIX, TOTAL, TWIN, assert_evidence, counts,
    json_replies,
};

#[derive(Clone, Copy)]
enum Delivery {
    Buffered,
    CompleteStream,
}

// the provider's answer to the warming call: a 4096-token 5-minute write, buffered or as a complete native stream
fn written(peers: &CachePeers, delivery: Delivery) -> Vec<Reply> {
    match delivery {
        Delivery::Buffered => json_replies(StatusCode::OK, slice::from_ref(&peers.script.written)),
        Delivery::CompleteStream => vec![Reply {
            status: StatusCode::OK,
            content_type: "text/event-stream",
            body: Bytes::from(peers.script.stream.clone()),
        }],
    }
}

// the current arm's counts, then the candidate's, for one comparison of two deployment ids
fn count_both_arms(peers: &CachePeers) {
    let script = counts(&[TOTAL, PREFIX, TOTAL, PREFIX]);
    peers.queue(&BOTH, Endpoint::CountTokens, &script);
}

// the warmed deployment stays warm, and the other arm has no observation of its own to read
fn assert_only_stay_warm(answer: &Value) {
    assert_eq!(answer["stay"]["cache_state"], "warm", "{answer}");
    assert_eq!(answer["switch"]["cache_state"], "unknown", "{answer}");
    assert_eq!(
        answer["switch"]["reason"], "no_compatible_observation",
        "{answer}"
    );
    assert!(answer["switch"]["evidence"].is_null(), "{answer}");
}

#[rstest]
#[case::buffered(Delivery::Buffered)]
#[case::complete_stream(Delivery::CompleteStream)]
fn observed_prediction_http(#[case] delivery: Delivery) {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    count_both_arms(&peers);
    let [cold, _] = peers.compared(&peers.predict(CURRENT, CANDIDATE));
    assert_eq!(
        cold.body["switch"]["cache_state"], "unknown",
        "{}",
        cold.body
    );
    let stream = matches!(delivery, Delivery::CompleteStream);
    let windows = peers.observe(
        &peers.message("cache-candidate", stream),
        &written(&peers, delivery),
    );
    let settled = peers.settle(CANDIDATE);
    count_both_arms(&peers);
    let [litellm, betterlite] = peers.compared(&peers.predict(CURRENT, CANDIDATE));
    let switch = &litellm.body["switch"];
    assert_eq!(switch["cache_state"], "warm", "{switch}");
    assert!(switch["reason"].is_null(), "{switch}");
    assert_eq!(switch["estimate"], switch["warm"], "{switch}");
    assert_eq!(
        switch["estimate"]["tokens"]["cache_read_input_tokens"], PREFIX,
        "{switch}"
    );
    assert_evidence(&switch["evidence"], &windows[0], settled[0]);
    assert_evidence(
        &betterlite.body["switch"]["evidence"],
        &windows[1],
        settled[1],
    );
    peers.close();
}

#[test]
fn read_without_prior_write_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    let read = json_replies(StatusCode::OK, slice::from_ref(&peers.script.read));
    peers.observe(&peers.message("cache-candidate", false), &read);
    // the twin's write comes after the read-only hit, so once the twin is warm the hit's callback has run too
    let warming = written(&peers, Delivery::Buffered);
    peers.observe(&peers.message("cache-twin", false), &warming);
    peers.settle(TWIN);
    count_both_arms(&peers);
    let [litellm, _] = peers.compared(&peers.predict(TWIN, CANDIDATE));
    assert_only_stay_warm(&litellm.body);
    peers.close();
}

#[test]
fn deployment_scope_http() {
    let Some(peers) = CachePeers::start() else {
        return;
    };
    let warming = written(&peers, Delivery::Buffered);
    peers.observe(&peers.message("cache-candidate", false), &warming);
    peers.settle(CANDIDATE);
    count_both_arms(&peers);
    // the twin shares the candidate's model and provider key, so only the deployment id keeps it cold
    let [litellm, _] = peers.compared(&peers.predict(CANDIDATE, TWIN));
    assert_only_stay_warm(&litellm.body);
    peers.close();
}

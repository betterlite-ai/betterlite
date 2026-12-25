use super::observe::{Probe, Want, Watch, observe};
use super::peers::{BudgetPeers, Setup};
use super::{CHAT_REDIS, ERROR_TEXT, KEY_CLOCKS, REQUESTS, Requests, SERVED, compared};

const SESSION: &str = include_str!("../../../fixtures/budget-lifecycle/session.yaml");
// one completion costs 2^-9, past this model cap, so the first call is admitted and the next one is refused
const MODEL_BUDGET: &str = "UPDATE \"LiteLLM_VerificationToken\" SET model_max_budget = '{\"budget-chat\": {\"max_budget\": 0.001, \"budget_duration\": \"1d\"}}'::jsonb WHERE user_id = 'budget-owner'";
// a config agent's id is the sha256 of its agent_name, budget-session-agent here
const SESSION_AGENT: &str = "UPDATE \"LiteLLM_VerificationToken\" SET agent_id = 'de9c94bd0afa952471132fda66bf4ab817c8a4cb991bda4c01546dce1d236b1c' WHERE user_id = 'budget-owner'";

// the limiter's own window spend, as /key/info reads it from the counters auth checks
const MODEL_USAGE: &str = "/info/model_max_budget_usage/budget-chat/current_spend";
const SESSION_COUNTER: &str = "{session_budget:budget-session-one}:spend";

#[test]
fn model_charge_http() {
    let setup = Setup {
        config: CHAT_REDIS,
        answers: SERVED,
        columns: &[MODEL_BUDGET],
        counters: &[],
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    let [served, _] = compared(&peers, &requests.chat, &[]);
    assert_eq!(served.status, 200);
    // the success callback writes the model counter after the answer, so the refusal waits for that write
    let usage = Probe::Answer(&requests.key_info, MODEL_USAGE);
    observe(&peers, &usage, Want::Spent, Watch::Until);
    let [refused, _] = compared(&peers, &requests.chat, &ERROR_TEXT);
    assert_ne!(refused.status, 200);
    compared(&peers, &requests.key_info, &KEY_CLOCKS);
    assert_eq!(peers.calls(), [1, 1]);
    peers.close().unwrap();
}

#[test]
fn session_charge_http() {
    let setup = Setup {
        config: SESSION,
        answers: SERVED,
        columns: &[SESSION_AGENT],
        counters: &[],
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    let [first, _] = compared(&peers, &requests.session_one, &[]);
    assert_eq!(first.status, 200);
    observe(
        &peers,
        &Probe::Counter(SESSION_COUNTER),
        Want::Spent,
        Watch::Until,
    );
    let [spent, _] = compared(&peers, &requests.session_one, &ERROR_TEXT);
    assert_eq!(spent.status, 429);
    let [other, _] = compared(&peers, &requests.session_two, &[]);
    assert_eq!(other.status, 200);
    assert_eq!(peers.calls(), [2, 2]);
    peers.close().unwrap();
}

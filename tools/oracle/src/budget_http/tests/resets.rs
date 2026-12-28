use rstest::rstest;

use super::observe::{Probe, Want, Watch, amount, observe};
use super::peers::{BudgetPeers, Setup};
use super::{ERROR_TEXT, KEY_COUNTER, REQUESTS, Requests, SERVED, compared};

const RESET: &str = include_str!("../../../fixtures/budget-lifecycle/reset.yaml");
const RESET_DISABLED: &str = include_str!("../../../fixtures/budget-lifecycle/reset-disabled.yaml");

// LiteLLM's pod lock key for the reset job, held here by a pod that is neither peer
const LEASE: &str = "cronjob_lock:reset_budget_job";
const WINDOW_COUNTER: &str =
    "spend:key:2aa36ed100886302d6062c258dda1aa9218996d306e0e125e5a4051a9e9a9236:window:1h";

// every exhausted row is already due an hour ago and has a valid one-day duration
const KEY_DUE: &str = "UPDATE \"LiteLLM_VerificationToken\" SET max_budget = 0.5, spend = 0.5, budget_duration = '1d', budget_reset_at = (now() AT TIME ZONE 'UTC') - interval '1 hour' WHERE user_id = 'budget-owner'";
const USER_DUE: &str = "UPDATE \"LiteLLM_UserTable\" SET max_budget = 0.5, spend = 0.5, budget_duration = '1d', budget_reset_at = (now() AT TIME ZONE 'UTC') - interval '1 hour' WHERE user_id = 'budget-owner'";
const TEAM_DUE: &str = "UPDATE \"LiteLLM_TeamTable\" SET max_budget = 0.5, spend = 0.5, budget_duration = '1d', budget_reset_at = (now() AT TIME ZONE 'UTC') - interval '1 hour' WHERE team_id = 'budget-team'";
const TEAM_KEY: &str = "UPDATE \"LiteLLM_VerificationToken\" SET team_id = 'budget-team' WHERE user_id = 'budget-owner'";
const TIER_DUE: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (budget_id, max_budget, budget_duration, budget_reset_at, created_by, updated_by) VALUES ('budget-tier', 0.5, '1d', (now() AT TIME ZONE 'UTC') - interval '1 hour', 'oracle', 'oracle')";
const TIER_KEY: &str = "UPDATE \"LiteLLM_VerificationToken\" SET budget_id = 'budget-tier', spend = 0.5 WHERE user_id = 'budget-owner'";
const WINDOW_DUE: &str = "UPDATE \"LiteLLM_VerificationToken\" SET budget_limits = jsonb_build_array(jsonb_build_object('budget_duration', '1h', 'max_budget', 0.5, 'reset_at', to_char((now() AT TIME ZONE 'UTC') - interval '1 hour', 'YYYY-MM-DD\"T\"HH24:MI:SS'))) WHERE user_id = 'budget-owner'";
// an unrelated budget due tomorrow, which no tick may touch
const BYSTANDER: &str = "UPDATE \"LiteLLM_UserTable\" SET max_budget = 1, spend = 0.25, budget_duration = '1d', budget_reset_at = (now() AT TIME ZONE 'UTC') + interval '1 day' WHERE user_id = 'budget-bystander'";
const BYSTANDER_SPEND: &str =
    "SELECT spend::text FROM \"LiteLLM_UserTable\" WHERE user_id = 'budget-bystander'";

// each reads 0 only once the spend is back at zero and the next reset time lies ahead
const KEY_RESET: &str = "SELECT (spend + CASE WHEN budget_reset_at > (now() AT TIME ZONE 'UTC') THEN 0 ELSE 1 END)::text FROM \"LiteLLM_VerificationToken\" WHERE user_id = 'budget-owner'";
const USER_RESET: &str = "SELECT (spend + CASE WHEN budget_reset_at > (now() AT TIME ZONE 'UTC') THEN 0 ELSE 1 END)::text FROM \"LiteLLM_UserTable\" WHERE user_id = 'budget-owner'";
const TEAM_RESET: &str = "SELECT (spend + CASE WHEN budget_reset_at > (now() AT TIME ZONE 'UTC') THEN 0 ELSE 1 END)::text FROM \"LiteLLM_TeamTable\" WHERE team_id = 'budget-team'";
const TIER_RESET: &str = "SELECT (k.spend + CASE WHEN b.budget_reset_at > (now() AT TIME ZONE 'UTC') THEN 0 ELSE 1 END)::text FROM \"LiteLLM_VerificationToken\" k JOIN \"LiteLLM_BudgetTable\" b ON b.budget_id = k.budget_id WHERE k.user_id = 'budget-owner'";
const WINDOW_RESET: &str = "SELECT CASE WHEN (budget_limits->0->>'reset_at')::timestamp > (now() AT TIME ZONE 'UTC') THEN '0' ELSE '1' END FROM \"LiteLLM_VerificationToken\" WHERE user_id = 'budget-owner'";

// the linked budget row carries its own database clocks into /key/info
const RESET_CLOCKS: [(&str, &str); 5] = [
    (
        "/info/created_at",
        "each peer's database stamps its own row",
    ),
    (
        "/info/updated_at",
        "each peer's database stamps its own row",
    ),
    ("/info/last_active", "each peer stamps its own call time"),
    (
        "/info/litellm_budget_table/created_at",
        "each peer's database stamps its own row",
    ),
    (
        "/info/litellm_budget_table/updated_at",
        "each peer's database stamps its own row",
    ),
];

// one reset phase: the rows it exhausts, the Redis counter that held the old spend, and the SELECT that reads 0 once reset
#[derive(Clone, Copy)]
struct Phase {
    columns: &'static [&'static str],
    counter: &'static str,
    reset: &'static str,
}

const KEY_PHASE: Phase = Phase {
    columns: &[KEY_DUE, BYSTANDER],
    counter: KEY_COUNTER,
    reset: KEY_RESET,
};
const USER_PHASE: Phase = Phase {
    columns: &[USER_DUE, BYSTANDER],
    counter: "spend:user:budget-owner",
    reset: USER_RESET,
};
const TEAM_PHASE: Phase = Phase {
    columns: &[TEAM_DUE, TEAM_KEY, BYSTANDER],
    counter: "spend:team:budget-team",
    reset: TEAM_RESET,
};
const TIER_PHASE: Phase = Phase {
    columns: &[TIER_DUE, TIER_KEY, BYSTANDER],
    counter: KEY_COUNTER,
    reset: TIER_RESET,
};
const WINDOW_PHASE: Phase = Phase {
    columns: &[WINDOW_DUE, BYSTANDER],
    counter: WINDOW_COUNTER,
    reset: WINDOW_RESET,
};

#[rstest]
#[case::key(KEY_PHASE)]
#[case::user(USER_PHASE)]
#[case::team(TEAM_PHASE)]
#[case::linked_tier(TIER_PHASE)]
#[case::key_window(WINDOW_PHASE)]
fn scheduled_reset_http(#[case] phase: Phase) {
    let counters = [(phase.counter, "0.5")];
    let setup = Setup {
        config: RESET,
        answers: SERVED,
        columns: phase.columns,
        counters: &counters,
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    // the row is due at boot, so the first tick resets it; the row, its counter and the bystander are watched, not the tick
    observe(
        &peers,
        &Probe::Column(phase.reset),
        Want::Cleared,
        Watch::Until,
    );
    observe(
        &peers,
        &Probe::Counter(phase.counter),
        Want::Cleared,
        Watch::Until,
    );
    let bystander = Want::Settled(amount("0.25"));
    observe(
        &peers,
        &Probe::Column(BYSTANDER_SPEND),
        bystander,
        Watch::Until,
    );
    let [served, _] = compared(&peers, &requests.chat, &[]);
    assert_eq!(served.status, 200);
    compared(&peers, &requests.key_info, &RESET_CLOCKS);
    peers.close().unwrap();
}

#[test]
fn reset_foreign_lease_http() {
    let setup = Setup {
        config: RESET,
        answers: SERVED,
        columns: KEY_PHASE.columns,
        counters: &[(LEASE, "foreign-pod"), (KEY_COUNTER, "0.5")],
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    let due = Probe::Column(KEY_RESET);
    let [refused, _] = compared(&peers, &requests.chat, &ERROR_TEXT);
    observe(&peers, &due, Want::Spent, Watch::Throughout);
    let [still, _] = compared(&peers, &requests.chat, &ERROR_TEXT);
    assert_eq!((still.status, peers.calls()), (refused.status, [0, 0]));
    // with the test-owned lease gone the next tick takes the lease itself and resets the row
    peers.delete(LEASE);
    observe(&peers, &due, Want::Cleared, Watch::Until);
    observe(
        &peers,
        &Probe::Counter(KEY_COUNTER),
        Want::Cleared,
        Watch::Until,
    );
    let [served, _] = compared(&peers, &requests.chat, &[]);
    assert_ne!(refused.status, 200);
    assert_eq!(served.status, 200);
    peers.close().unwrap();
}

#[test]
fn reset_disabled_http() {
    let setup = Setup {
        config: RESET_DISABLED,
        answers: SERVED,
        columns: KEY_PHASE.columns,
        counters: &[],
    };
    let Some(peers) = BudgetPeers::start(&setup) else {
        return;
    };
    let requests: Requests = serde_saphyr::from_str(REQUESTS).unwrap();
    let [refused, _] = compared(&peers, &requests.chat, &ERROR_TEXT);
    observe(
        &peers,
        &Probe::Column(KEY_RESET),
        Want::Spent,
        Watch::Throughout,
    );
    let [still, _] = compared(&peers, &requests.chat, &ERROR_TEXT);
    assert_eq!((still.status, peers.calls()), (refused.status, [0, 0]));
    assert_ne!(refused.status, 200);
    peers.close().unwrap();
}

use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::{
    GROUP, Harness, Services, Step, group, groups, json, name, one_hop, script, with_metadata,
};
use crate::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use crate::router_predicates::JsonMap;

// each check's (target group, caller team) pairs, in the order the walk asked
#[derive(Default)]
struct CallerChecks {
    access: Mutex<Vec<(String, Option<String>)>>,
    budget: Mutex<Vec<(String, Option<String>)>>,
}

fn seen(model_group: &str, caller: Option<&UserAPIKeyAuth>) -> (String, Option<String>) {
    (
        model_group.to_owned(),
        caller.and_then(team_id).map(str::to_owned),
    )
}

#[async_trait]
impl FallbackAccessCheck for CallerChecks {
    async fn authorized(
        &self,
        model_group: &str,
        _request: &JsonMap,
        caller: Option<&UserAPIKeyAuth>,
    ) -> bool {
        self.access.lock().unwrap().push(seen(model_group, caller));
        true
    }
}

#[async_trait]
impl FallbackBudgetCheck for CallerChecks {
    async fn within_budget(
        &self,
        model_group: &str,
        _request: &JsonMap,
        caller: Option<&UserAPIKeyAuth>,
    ) -> bool {
        self.budget.lock().unwrap().push(seen(model_group, caller));
        true
    }
}

// a request whose body names another key, which no check may see in place of the run's caller
fn forged_request() -> JsonMap {
    with_metadata(
        GROUP,
        &[("user_api_key_auth", json(r#"{"team_id":"forged"}"#))],
    )
}

// three failures walk two levels of the wildcard chain, so a and c are checked on a nested hop
async fn walk_with(caller: Option<&UserAPIKeyAuth>) -> CallerChecks {
    let harness = Harness::new(
        vec![group("*", vec![name("a"), name("b"), name("c")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("a"),
        Step::failed("b"),
        Step::ok(),
    ]);
    let checks = CallerChecks::default();
    let services = Services {
        access: Some(&checks),
        budget: Some(&checks),
        caller,
        observers: &[],
    };
    let mut request = forged_request();
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(groups(&source), [GROUP, "a", "b", "c"]);
    checks
}

fn every_hop(team: Option<&str>) -> Vec<(String, Option<String>)> {
    ["a", "b", "a", "c"]
        .into_iter()
        .map(|target| (target.to_owned(), team.map(str::to_owned)))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn caller_of_the_run_reaches_both_checks_on_every_hop() {
    let fields = serde_json::from_str(r#"{"team_id":"owner"}"#).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let checks = walk_with(Some(&caller)).await;
    assert_eq!(*checks.access.lock().unwrap(), every_hop(Some("owner")));
    assert_eq!(*checks.budget.lock().unwrap(), every_hop(Some("owner")));
}

#[tokio::test(start_paused = true)]
async fn caller_absent_from_the_run_stays_absent_whatever_the_body_names() {
    let checks = walk_with(None).await;
    assert_eq!(*checks.access.lock().unwrap(), every_hop(None));
    assert_eq!(*checks.budget.lock().unwrap(), every_hop(None));
}

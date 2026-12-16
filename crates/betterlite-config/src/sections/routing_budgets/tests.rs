#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("{}", false)]
#[case::empty("optional_pre_call_checks: []", false)]
#[case::other("optional_pre_call_checks: [prompt_caching]", false)]
#[case::requested("optional_pre_call_checks: [prompt_caching, os.environ/CHECK]", true)]
fn routing_budgets_config(#[case] settings: &str, #[case] enabled: bool) {
    let lookup = BTreeMap::from([("CHECK".to_owned(), "router_budget_limiting".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&format!("router_settings:\n  {settings}\n"))
        .unwrap();
    assert_eq!(config.sections.routing_budgets.enabled, enabled);
}

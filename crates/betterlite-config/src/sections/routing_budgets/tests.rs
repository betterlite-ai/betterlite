#![cfg(test)]

use crate::loader::ConfigLoader;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("{}", false, false)]
#[case::empty("optional_pre_call_checks: []", false, false)]
#[case::other("optional_pre_call_checks: [prompt_caching]", false, false)]
#[case::requested(
    "optional_pre_call_checks: [prompt_caching, os.environ/CHECK]",
    true,
    false
)]
#[case::before_prompt_caching(
    "optional_pre_call_checks: [os.environ/CHECK, prompt_caching]",
    true,
    true
)]
#[case::without_prompt_caching("optional_pre_call_checks: [router_budget_limiting]", true, false)]
#[case::first_prompt_caching_counts(
    "optional_pre_call_checks: [prompt_caching, router_budget_limiting, prompt_caching]",
    true,
    false
)]
fn routing_budgets_config(
    #[case] settings: &str,
    #[case] enabled: bool,
    #[case] before_prompt_caching: bool,
) {
    let lookup = BTreeMap::from([("CHECK".to_owned(), "router_budget_limiting".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&format!("router_settings:\n  {settings}\n"))
        .unwrap();
    let section = config.sections.routing_budgets;
    assert_eq!(section.enabled, enabled);
    assert_eq!(section.before_prompt_caching, before_prompt_caching);
}

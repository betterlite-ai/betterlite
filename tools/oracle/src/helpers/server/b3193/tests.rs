#![cfg(test)]

use std::fs;
use std::path::Path;

use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::helpers::{HelperRun, ORACLE_DIR, run_case};
use rstest::rstest;

#[rstest]
#[case::legacy_basic("public/model-hub/legacy-route-basic")]
#[case::legacy_health_swallowed("public/model-hub/legacy-route-health-swallowed")]
#[case::legacy_no_database("public/model-hub/legacy-route-no-database")]
#[case::legacy_no_router("public/model-hub/legacy-route-no-router-400")]
#[case::list_default_page("public/model-hub/v1-list-default-page")]
#[case::list_filter_providers("public/model-hub/v1-list-filter-providers")]
#[case::list_filter_features_or("public/model-hub/v1-list-filter-features-or")]
#[case::list_sort_by_cost("public/model-hub/v1-list-sort-by-cost")]
#[case::list_search_by_group("public/model-hub/v1-list-search-by-group")]
#[case::list_pagination("public/model-hub/v1-list-pagination-and-tiebreaker")]
#[case::list_health_enriched("public/model-hub/v1-list-health-enriched-success")]
#[case::list_health_failure("public/model-hub/v1-list-health-lookup-failure-empty-health")]
#[case::list_no_router("public/model-hub/v1-list-no-router-400")]
#[case::list_bad_operator("public/model-hub/v1-list-bad-filter-operator-400")]
#[case::list_bad_sort("public/model-hub/v1-list-unsupported-sort-field-400")]
#[case::facet_providers("public/model-hub/v1-facet-providers")]
#[case::facet_modes("public/model-hub/v1-facet-modes")]
#[case::facet_features("public/model-hub/v1-facet-features-or-semantics")]
#[case::facet_unsupported("public/model-hub/v1-facet-unsupported-facet-422")]
#[case::facet_with_filter("public/model-hub/v1-facet-with-filter")]
#[case::facet_health_not_fetched("public/model-hub/v1-facet-health-not-fetched")]
fn replays_b3193_public_model_hub_against_litellm(#[case] name: &str) {
    let root = Path::new(ORACLE_DIR);
    let source = fs::read_to_string(root.join(format!("cases/{name}.yaml"))).unwrap();
    let case = serde_saphyr::from_str::<HelperCase>(&source).unwrap();
    let result = run_case(&[crate::GROUP], &case, false).unwrap();
    assert!(matches!(result, HelperRun::Match));
}

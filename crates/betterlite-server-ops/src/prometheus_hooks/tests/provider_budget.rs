use rstest::rstest;

use super::support::{dec, fixture, labels_seen, series_label, totals};

const PROVIDER_REMAINING: &str = "litellm_provider_remaining_budget_metric";

#[rstest]
#[case::under_the_limit("30", "100", "70")]
#[case::nothing_spent("0", "100", "100")]
#[case::over_the_limit("120", "100", "-20")]
#[test]
fn the_gauge_is_the_limit_less_the_spend(
    #[case] spend: &str,
    #[case] limit: &str,
    #[case] remaining: &str,
) {
    let fixture = fixture();
    fixture
        .hooks
        .track_provider_remaining("openai", dec(spend), dec(limit));
    assert_eq!(
        totals(&fixture.registry, PROVIDER_REMAINING),
        vec![dec(remaining)]
    );
    assert_eq!(
        series_label(&fixture.registry, PROVIDER_REMAINING, "api_provider"),
        "openai"
    );
}

#[test]
fn each_provider_keeps_its_own_series_and_a_later_read_replaces_it() {
    let fixture = fixture();
    let hooks = &fixture.hooks;
    hooks.track_provider_remaining("openai", dec("10"), dec("100"));
    hooks.track_provider_remaining("azure", dec("1"), dec("5"));
    hooks.track_provider_remaining("openai", dec("40"), dec("100"));
    assert_eq!(
        labels_seen(&fixture.registry, PROVIDER_REMAINING),
        vec!["openai".to_owned(), "azure".to_owned()]
    );
    assert_eq!(
        totals(&fixture.registry, PROVIDER_REMAINING),
        vec![dec("60"), dec("4")]
    );
}

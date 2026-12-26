#![cfg(test)]

use super::{query::Filter, sql::statement};
use rstest::rstest;

#[rstest]
#[case::all(Filter::All, (true, true))]
#[case::injected(Filter::Injected, (false, false))]
#[case::hits(Filter::Hits, (true, false))]
fn fixed_filters(#[case] filter: Filter, #[case] tokens: (bool, bool)) {
    let sql = statement(filter);
    assert_eq!(sql.contains("cache_read_input_tokens"), tokens.0);
    assert_eq!(sql.contains("cache_creation_input_tokens"), tokens.1);
    assert!(sql.contains("COALESCE(LOWER(cache_hit), 'false') != 'true'"));
    assert!(sql.contains("ORDER BY \"startTime\" DESC, request_id DESC LIMIT $3::integer"));
    assert!(sql.contains(
        "(\"startTime\", request_id) < (($4::text::timestamptz AT TIME ZONE 'UTC'), $5::text)"
    ));
    assert!(sql.contains("\"startTime\" >= ($1::text::timestamptz AT TIME ZONE 'UTC')"));
    assert!(sql.contains("\"startTime\" <= ($2::text::timestamptz AT TIME ZONE 'UTC')"));
    assert!(sql.contains("jsonb_typeof(metadata->'usage_object') = 'object'"));
    assert!(sql.contains("jsonb_typeof(metadata->'cost_breakdown') = 'object'"));
}

#[test]
fn numeric_and_boolean_fallbacks() {
    let sql = statement(Filter::All);
    assert!(sql.contains("TRUNC(COALESCE(NULLIF((CASE WHEN jsonb_typeof(metadata #> '{usage_object,cache_read_input_tokens}') = 'number'"));
    assert!(sql.contains(
        "::numeric WHEN metadata #> '{usage_object,cache_read_input_tokens}' = 'true'::jsonb THEN 1"
    ));
    assert!(sql.contains("= 'false'::jsonb THEN 0 END), 0)"));
    assert!(
        sql.find("cache_creation_input_tokens").unwrap()
            < sql
                .find("prompt_tokens_details,cache_write_tokens")
                .unwrap()
    );
    assert!(
        sql.find("prompt_tokens_details,cache_write_tokens")
            .unwrap()
            < sql
                .find("prompt_tokens_details,cache_creation_tokens")
                .unwrap()
    );
    assert!(sql.contains("metadata->>'litellm_gateway_injected_cache' = '' OR metadata->>'litellm_gateway_injected_cache' = model_id"));
}

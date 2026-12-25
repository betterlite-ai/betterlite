use rstest::rstest;

use super::support::{DEFAULT, Options, Scenario, expected, observe};

const ZERO_COUNT: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":0,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const NEGATIVE_COUNT: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":-1,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const OVERSIZED_COUNT: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":1000001,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const NEGATIVE_RATE: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":2,"cost_per_ptu_per_hour":-1,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const OVERSIZED_RATE: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":2,"cost_per_ptu_per_hour":1000001,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const INVERTED_WINDOW: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":2,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-02-01T00:00:00Z","ptu_effective_to":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const FRACTIONAL_COUNT: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":2.5,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const STORED_OVERSIZED_COUNT: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","db_model":true,"ptu_count":1000001,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const STORED_NEGATIVE_RATE: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","db_model":true,"ptu_count":2,"cost_per_ptu_per_hour":-1,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const STORED_INVERTED_WINDOW: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","db_model":true,"ptu_count":2,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-02-01T00:00:00Z","ptu_effective_to":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const VALID: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","team_id":"t","ptu_count":2,"cost_per_ptu_per_hour":3.5,"ptu_effective_from":"2026-01-01T00:00:00Z","ptu_effective_to":"2026-02-01T00:00:00Z"},"declared_id":"pt-1"}"#;
const STORED_VALID: &str = r#"{"model_name":"g","litellm_params":{"model":"azure/x"},"model_info":{"id":"pt-1","db_model":true,"ptu_count":2,"cost_per_ptu_per_hour":3.5,"ptu_effective_from":"2026-01-01T00:00:00Z"},"declared_id":"pt-1"}"#;

const COUNT_BOUND: &str = "ptu_count must be a positive integer no greater than 1000000";
const RATE_BOUND: &str = "cost_per_ptu_per_hour must be a finite number between 0 and 1000000.0";
const WINDOW: &str = "ptu_effective_to must be after ptu_effective_from";

const SKIPPING: Options = Options {
    ignore: true,
    ..DEFAULT
};

const SKIPPING_ATTRIBUTED: Options = Options {
    ptu: true,
    ignore: true,
    ..DEFAULT
};

const ATTRIBUTED: Options = Options {
    ptu: true,
    ..DEFAULT
};

#[rstest]
#[case::zero_count_off(ZERO_COUNT, SKIPPING)]
#[case::zero_count_on(ZERO_COUNT, SKIPPING_ATTRIBUTED)]
#[case::negative_count_off(NEGATIVE_COUNT, SKIPPING)]
#[case::negative_count_on(NEGATIVE_COUNT, SKIPPING_ATTRIBUTED)]
#[case::oversized_count_off(OVERSIZED_COUNT, SKIPPING)]
#[case::oversized_count_on(OVERSIZED_COUNT, SKIPPING_ATTRIBUTED)]
#[case::negative_rate_off(NEGATIVE_RATE, SKIPPING)]
#[case::negative_rate_on(NEGATIVE_RATE, SKIPPING_ATTRIBUTED)]
#[case::oversized_rate_off(OVERSIZED_RATE, SKIPPING)]
#[case::oversized_rate_on(OVERSIZED_RATE, SKIPPING_ATTRIBUTED)]
#[case::inverted_window_off(INVERTED_WINDOW, SKIPPING)]
#[case::inverted_window_on(INVERTED_WINDOW, SKIPPING_ATTRIBUTED)]
#[case::fractional_count_off(FRACTIONAL_COUNT, SKIPPING)]
#[case::fractional_count_on(FRACTIONAL_COUNT, SKIPPING_ATTRIBUTED)]
#[case::stored_count_off(STORED_OVERSIZED_COUNT, SKIPPING)]
#[case::stored_count_on(STORED_OVERSIZED_COUNT, SKIPPING_ATTRIBUTED)]
#[case::stored_rate_off(STORED_NEGATIVE_RATE, SKIPPING)]
#[case::stored_rate_on(STORED_NEGATIVE_RATE, SKIPPING_ATTRIBUTED)]
#[case::stored_window_off(STORED_INVERTED_WINDOW, SKIPPING)]
#[case::stored_window_on(STORED_INVERTED_WINDOW, SKIPPING_ATTRIBUTED)]
#[tokio::test]
async fn ptu_bounds_skip_a_row_out_of_bounds(
    #[case] entry: &'static str,
    #[case] options: Options,
) {
    assert_eq!(
        observe(Scenario::Create(entry, options)).await,
        expected(Ok("null"))
    );
}

#[rstest]
#[case::count(OVERSIZED_COUNT, DEFAULT, COUNT_BOUND)]
#[case::count_attributed(OVERSIZED_COUNT, ATTRIBUTED, COUNT_BOUND)]
#[case::rate(NEGATIVE_RATE, DEFAULT, RATE_BOUND)]
#[case::window(INVERTED_WINDOW, DEFAULT, WINDOW)]
#[case::window_attributed(INVERTED_WINDOW, ATTRIBUTED, WINDOW)]
#[case::stored_count(STORED_OVERSIZED_COUNT, ATTRIBUTED, COUNT_BOUND)]
#[case::stored_window(STORED_INVERTED_WINDOW, DEFAULT, WINDOW)]
#[case::fractional_count(FRACTIONAL_COUNT, DEFAULT, "ptu_count must be an integer")]
#[tokio::test]
async fn ptu_bounds_raise_model_info_text(
    #[case] entry: &'static str,
    #[case] options: Options,
    #[case] message: &str,
) {
    assert_eq!(
        observe(Scenario::Create(entry, options)).await,
        expected(Err(message))
    );
}

#[rstest]
#[case::valid_off(VALID, SKIPPING)]
#[case::valid_on(VALID, SKIPPING_ATTRIBUTED)]
#[case::stored_valid_off(STORED_VALID, SKIPPING)]
#[case::stored_valid_on(STORED_VALID, SKIPPING_ATTRIBUTED)]
#[tokio::test]
async fn ptu_bounds_keep_a_valid_row(#[case] entry: &'static str, #[case] options: Options) {
    let registered = observe(Scenario::Field {
        entry,
        options,
        section: "model_info",
        key: "id",
    })
    .await;
    assert_eq!(registered, expected(Ok(r#""pt-1""#)));
}

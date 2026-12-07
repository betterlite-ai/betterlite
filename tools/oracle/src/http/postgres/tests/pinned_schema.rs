#![cfg(test)]

use std::path::Path;

use betterlite_postgres_fixture::connection::RandomDatabaseName;
use rust_decimal::Decimal;
use serde_json::Value;

use crate::OracleError;
use crate::case::HttpCase;
use crate::case::decode_case;
use crate::cli::Options;
use crate::http::Response;
use crate::runner::run_group_with_url;

use super::capture_pair;
use super::postgres_url;
use super::unique_root;

const PLAIN_BUDGET_CASE: &str = "name: plain-seed-budget-list
config: 'general_settings: {master_key: oracle-master}'
env: {}
request: {method: GET, path: /budget/list, headers: {Authorization: 'Bearer oracle-master'}, body: null}
upstream: []
database: {seed: {users: [{user_id: fixture-admin}], budgets: [{budget_id: budget-a, user_id: fixture-admin, max_budget: 6, soft_budget: 3}]}}
compare: {headers: [], headers_present: [], upstream_headers: [], ignore: [{pointer: /0/created_at, why: each fixture database stamps its own row creation time}, {pointer: /0/updated_at, why: each fixture database stamps its own row update time}]}
";

// the corpus seed's row carries soft_budget, so decode_case must read it from bytes rather than reject the field
pub(super) fn replay_budget_seed(result: Result<HttpCase, OracleError>) {
    let case = result.expect("the soft budget seed decodes");
    let database = case
        .database
        .expect("the soft budget seed names a database");
    let budget = database
        .seed
        .budgets
        .first()
        .expect("the soft budget seed names a budget");
    assert_eq!(budget.max_budget, Some(Decimal::new(6, 0)));
    assert_eq!(budget.soft_budget, Some(Decimal::new(3, 0)));
}

#[test]
fn plain_seed_lists_pinned_budget_columns() {
    let case = decode_case(Path::new("<bytes>"), PLAIN_BUDGET_CASE.as_bytes()).unwrap();
    let options = Options {
        self_check: true,
        paths: Vec::new(),
    };
    let root = unique_root("plain-seed-budget-list");
    let url = postgres_url();
    let results = run_group_with_url(
        &options,
        &root,
        &[case],
        Some(&url),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_eq!(results, [false]);
    let (first, second) = capture_pair(&root, "plain-seed-budget-list");
    assert_budget_row(&first);
    assert_budget_row(&second);
}

fn assert_budget_row(capture: &Response) {
    assert_eq!(capture.status, 200);
    let rows = capture
        .body
        .as_array()
        .expect("the budget list is a JSON array");
    assert_eq!(rows.len(), 1, "the fixture seeds one budget");
    let row = rows.first().expect("the budget list has a row");
    assert_eq!(
        row.get("soft_budget").and_then(Value::as_f64),
        Some(3.0_f64),
        "soft_budget is listed: {row}"
    );
    assert_eq!(
        row.get("max_budget").and_then(Value::as_f64),
        Some(6.0_f64),
        "max_budget is listed: {row}"
    );
    for column in [
        "tpd_limit",
        "allowed_models",
        "temp_budget_increase",
        "temp_budget_expiry",
    ] {
        assert!(row.get(column).is_some(), "{column} is missing from {row}");
    }
}

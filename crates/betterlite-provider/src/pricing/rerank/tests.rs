#![cfg(test)]

use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankBilledUnits;
use rust_decimal::Decimal;

use super::{numeric, rerank_cost};

fn units(source: &str) -> RerankBilledUnits {
    serde_json::from_str(source).unwrap()
}

fn record(source: &str) -> PriceRecord {
    serde_json::from_str(source).unwrap()
}

fn expected(prompt: &str) -> GenericCostResult {
    GenericCostResult {
        prompt_cost: Decimal::from_str_exact(prompt).unwrap(),
        completion_cost: Decimal::ZERO,
    }
}

#[test]
fn jina_uses_token_rate_and_total_tokens() {
    let billed = units(r#"{"total_tokens":3,"search_units":9}"#);
    assert_eq!(
        rerank_cost("jina_ai", Some(&billed), |key| {
            assert_eq!(key, "input_cost_per_token");
            Ok(Some(Decimal::new(2, 1)))
        })
        .unwrap(),
        expected("0.6")
    );
}

#[test]
fn voyage_uses_token_rate_and_total_tokens() {
    let billed = units(r#"{"total_tokens":4,"search_units":1}"#);
    assert_eq!(
        rerank_cost("voyage", Some(&billed), |key| {
            assert_eq!(key, "input_cost_per_token");
            Ok(Some(Decimal::new(25, 2)))
        })
        .unwrap(),
        expected("1")
    );
}

#[test]
fn other_providers_use_query_rate_and_search_units() {
    let billed = units(r#"{"total_tokens":3,"search_units":2}"#);
    assert_eq!(
        rerank_cost("cohere", Some(&billed), |key| {
            assert_eq!(key, "input_cost_per_query");
            Ok(Some(Decimal::new(5, 2)))
        })
        .unwrap(),
        expected("0.1")
    );
}

#[test]
fn missing_units_and_missing_rate_are_free() {
    let billed = units(r#"{"search_units":null}"#);
    assert_eq!(
        rerank_cost("cohere", Some(&billed), |_| Ok(Some(Decimal::ONE))).unwrap(),
        expected("0")
    );
    assert_eq!(
        rerank_cost("cohere", Some(&units(r#"{"search_units":2}"#)), |_| Ok(
            None
        ))
        .unwrap(),
        expected("0")
    );
}

#[test]
fn numeric_prices_keep_decimal_and_boolean_values() {
    let rates = record(r#"{"rate":0.125,"free":false,"bad":"0.5"}"#);
    assert_eq!(
        numeric(Some(&rates), "rate").unwrap(),
        Some(Decimal::new(125, 3))
    );
    assert_eq!(numeric(Some(&rates), "free").unwrap(), Some(Decimal::ZERO));
    assert_eq!(numeric(Some(&rates), "missing").unwrap(), None);
    assert!(matches!(numeric(Some(&rates), "bad"), Ok(None)));
}

#[test]
fn malformed_decimal_rate_is_typed() {
    let rates = record(r#"{"rate":1e9999}"#);
    assert!(matches!(
        numeric(Some(&rates), "rate"),
        Err(PolicyError::InvalidPrice(_))
    ));
}

#[test]
fn multiplication_overflow_is_typed() {
    let billed = units(r#"{"search_units":2}"#);
    assert!(matches!(
        rerank_cost("cohere", Some(&billed), |_| Ok(Some(Decimal::MAX))),
        Err(PolicyError::Overflow)
    ));
}

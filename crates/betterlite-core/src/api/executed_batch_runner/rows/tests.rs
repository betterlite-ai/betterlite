use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::{ResultKind, budget_number, text_or_null};

#[test]
fn result_kinds_name_the_published_files() {
    assert_eq!(ResultKind::Output.name(), "output");
    assert_eq!(ResultKind::Error.name(), "error");
}

#[test]
fn metadata_budget_preserves_float_precision_and_optional_key() {
    assert_eq!(budget_number(None).unwrap(), Json::Null);
    assert_eq!(
        budget_number(Some(Decimal::new(4, 0))).unwrap(),
        Json::Number(serde_json::Number::from_f64(4.0).unwrap())
    );
    assert_eq!(
        budget_number(Some(Decimal::new(425, 2))).unwrap(),
        Json::Number(serde_json::Number::from_f64(4.25).unwrap())
    );
    assert_eq!(text_or_null(None), Json::Null);
    assert_eq!(text_or_null(Some("key")), Json::Text("key".to_owned()));
}

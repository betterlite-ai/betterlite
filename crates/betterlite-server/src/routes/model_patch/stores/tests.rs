#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::PriceRecord;

use super::record_json;

// PriceRecord keeps only a shape marker for composite values, so the cost-map echo drops arrays and objects.
#[test]
fn nested_cost_fields_drop() {
    let record: PriceRecord = serde_json::from_str(
        r#"{"input_cost_per_token":1e-06,"tiered_pricing":{"tiers":[{"range":[0,1000]}]}}"#,
    )
    .expect("the record decodes");
    let echo = record_json(&record);
    assert!(
        !echo.contains_key("tiered_pricing"),
        "the nested price table is dropped: {echo:?}"
    );
    assert!(matches!(
        echo.get("input_cost_per_token"),
        Some(Json::Number(_))
    ));
}

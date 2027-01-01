#![cfg(test)]
use super::{Json, http};
use rust_decimal::Decimal;
#[tokio::test]
async fn auto_router_preview_behaviors() {
    let model = http::adaptive().await;
    assert_eq!(model.model_name, "live");
    assert_eq!(model.params_cost, Some(Decimal::new(2, 6)));
    assert_eq!(model.preferences.unwrap().quality_tier, 2);
    let (status, body) = http::cross_team().await;
    assert_eq!(status, 200);
    assert_eq!(body["routed_model_configured"], Json::Bool(true));
}

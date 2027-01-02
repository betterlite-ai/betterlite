#![cfg(test)]
use super::{Json, http};
use rust_decimal::Decimal;
#[tokio::test]
async fn auto_router_preview_behaviors() {
    let (model, selected, repriced) = Box::pin(http::adaptive()).await;
    assert_eq!(selected["routed_model"], Json::Text("fast".to_owned()));
    assert_eq!(
        repriced["routed_model"],
        Json::Text("live-candidate".to_owned())
    );
    assert_eq!(model.model_name, "live-candidate");
    assert_eq!(model.params_cost, Some(Decimal::new(2, 6)));
    assert_eq!(model.preferences.unwrap().quality_tier, 2);
    let (status, body) = http::cross_team().await;
    assert_eq!(status, 200);
    assert_eq!(body["routed_model_configured"], Json::Bool(true));
}

#[tokio::test]
async fn auto_router_preview_boundaries() {
    let (unscoped, scoped) = Box::pin(http::restricted()).await;
    assert_eq!(unscoped["routed_model"], Json::Text("outside".to_owned()));
    assert_eq!(scoped["routed_model"], unscoped["routed_model"]);
    assert_eq!(unscoped["routed_model_configured"], Json::Bool(true));
    assert_eq!(scoped["routed_model_configured"], Json::Bool(false));
}

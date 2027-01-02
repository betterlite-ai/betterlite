#![cfg(test)]
use super::accounting::{CLASSIFY, EMBED, KEY, Scenario, member};
use super::{Json, object, rstest};
use betterlite_http_fixture::error::FixtureError;
use rust_decimal::Decimal;
#[rstest]
#[case::classifier(CLASSIFY, 110, 1)]
#[case::query(EMBED, 100, 3)]
#[tokio::test]
async fn auto_router_preview_behaviors(
    #[case] mode: &str,
    #[case] micros: i64,
    #[case] calls: usize,
) {
    let result = Box::pin(member(mode, Scenario::Allowed)).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(result.body["routed_model"], Json::Text("large".to_owned()));
    let requests = result.traffic.unwrap();
    assert_eq!(requests.len(), calls);
    if mode == EMBED {
        assert!(requests.last().unwrap().body.contains("what is 2+2"));
    }
    let cost = Decimal::new(micros, 6);
    let keys = result.spend.key_list_transactions;
    assert_eq!(keys.len(), 1);
    assert!(!keys.contains_key("unrelated"));
    assert_eq!(keys[KEY].0, cost);
    assert_eq!(result.spend.team_list_transactions["t"].0, cost);
}
#[tokio::test]
async fn auto_router_preview_boundaries() {
    let denied = Box::pin(member(CLASSIFY, Scenario::Exhausted)).await;
    assert_eq!(denied.status, 422, "{:?}", denied.body);
    assert_eq!(
        object(denied.body.get("error")).unwrap()["type"],
        Json::Text("budget_exceeded".to_owned())
    );
    assert!(matches!(denied.traffic, Err(FixtureError::NoRequest)));
    assert!(denied.spend.key_list_transactions.is_empty());
}
mod admin;
mod fallback;
mod revocation;

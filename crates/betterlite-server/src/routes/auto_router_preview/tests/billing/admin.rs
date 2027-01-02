#![cfg(test)]

use super::super::{Json, accounting::admin, object};
use betterlite_models::key_digest::hashing::hash_token;
use rust_decimal::Decimal;

#[tokio::test]
async fn auto_router_preview_behaviors() {
    let result = Box::pin(admin()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(result.body["routed_model"], Json::Text("large".to_owned()));
    let decision = object(result.body.get("routing_decision")).unwrap();
    assert_eq!(decision["tier"], Json::Text("COMPLEX".to_owned()));
    let requests = result.traffic.unwrap();
    assert_eq!(requests.len(), 1);
    let judge = requests.first().unwrap();
    assert!(
        judge
            .head
            .to_lowercase()
            .contains("authorization: bearer sk-fake")
    );
    assert!(judge.body.contains("what is 2+2"));
    let keys = result.spend.key_list_transactions;
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[&hash_token("sk-owner")].0, Decimal::new(110, 6));
    let other = keys
        .get(&hash_token("sk-unrelated"))
        .map_or(Decimal::ZERO, |entry| entry.0);
    assert_eq!(other, Decimal::ZERO);
}

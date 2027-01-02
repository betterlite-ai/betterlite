#![cfg(test)]
use super::accounting::interrupted;
#[tokio::test]
async fn auto_router_preview_boundaries() {
    let (settled, later, bytes) = Box::pin(interrupted()).await;
    assert!(bytes < 0x0010_0000);
    assert!(!later);
    assert!(settled.key_list_transactions.is_empty());
    assert!(settled.team_list_transactions.is_empty());
}

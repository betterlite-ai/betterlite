#![cfg(test)]
use super::{EMBED, Json, Scenario, member};
#[tokio::test]
async fn auto_router_preview_behaviors() {
    let result = Box::pin(member(EMBED, Scenario::QueryFailure)).await;
    assert_eq!(result.status, 200);
    assert_eq!(result.body["routed_model"], Json::Text("small".to_owned()));
    let requests = result.traffic.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.last().unwrap().body.contains("what is 2+2"));
}

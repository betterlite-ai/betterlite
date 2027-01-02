#![cfg(test)]

use super::super::{Json, accounting::revoked, object};

#[tokio::test]
async fn auto_router_preview_boundaries() {
    let (status, body) = Box::pin(revoked()).await;
    assert_eq!(status, 403, "{body:?}");
    let detail = object(body.get("detail")).unwrap();
    assert_eq!(
        detail["error"],
        Json::Text("the caller is not a member of team \"t\"".to_owned())
    );
}

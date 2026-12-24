#![cfg(test)]

use super::{Error, StatusCode, Teams, UserRole, authorize, caller, parse};
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn router_preview_validation_boundaries() {
    let mut bytes = b"{}".to_vec();
    bytes.resize(0x0010_0000, b' ');
    parse(&bytes).unwrap();
    bytes.push(b' ');
    assert!(matches!(parse(&bytes), Err(Error::TooLarge)));
    assert!(matches!(parse(b"{"), Err(Error::Json(_))));
    let actor = caller(UserRole::Team, None);
    let missing = authorize(&actor, Some("t"), None).await.unwrap_err();
    assert_eq!(
        missing.rejection().status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let read = authorize(&actor, Some("pending"), Some(&Teams));
    assert!(timeout(Duration::from_millis(10), read).await.is_err());
}

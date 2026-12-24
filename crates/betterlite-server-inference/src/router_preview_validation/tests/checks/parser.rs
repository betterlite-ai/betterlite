#![cfg(test)]

use super::{PreviewError, Request, StatusCode, Teams, UserRole, authorize, caller, parse};
use tokio::time::{Duration, timeout};

#[tokio::test(start_paused = true)]
async fn router_preview_validation_boundaries() {
    let mut bytes = b"{}".to_vec();
    bytes.resize(0x0010_0000, b' ');
    parse::<Request>(&bytes).unwrap();
    bytes.push(b' ');
    assert!(matches!(
        parse::<Request>(&bytes),
        Err(PreviewError::TooLarge)
    ));
    assert!(matches!(parse::<Request>(b"{"), Err(PreviewError::Body(_))));
    assert!(matches!(
        parse::<Request>(b"[null,null,{}]"),
        Err(PreviewError::Body(_))
    ));
    let (_, actor) = caller(UserRole::Team, None);
    let missing = authorize(&actor, Some("t"), None).await.unwrap_err();
    assert_eq!(
        missing.rejection().status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let read = authorize(&actor, Some("pending"), Some(&Teams));
    timeout(Duration::from_millis(10), read).await.unwrap_err();
}

use secrecy::SecretString;

use super::log_capture::capture;
use super::{World, caller, row};

// the lookup logs the alias and whether a token is stored, never the stored row or its token
#[tokio::test]
async fn lookup_logs_alias_and_has_token() {
    let mut stored = row(Some("user-1"), None);
    stored.key_alias = Some(String::from("alias-1"));
    stored.token = Some(SecretString::from("sk-stored-secret"));
    let world = World::new(Some(stored));
    let (logs, _guard) = capture(tracing::Level::DEBUG);
    world
        .run(&caller("user-1", None), None, Some("hash"))
        .await
        .expect("the owner regenerates the key");
    let logged = logs.contents();
    assert!(logged.contains("Key regeneration requested"));
    assert!(logged.contains("key_in_db"));
    assert!(logged.contains("alias-1"));
    assert!(logged.contains("has_token=true"));
    assert!(!logged.contains("sk-stored-secret"));
}

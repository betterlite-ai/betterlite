use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use secrecy::SecretString;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use super::{World, caller, row};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

fn capture(level: tracing::Level) -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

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

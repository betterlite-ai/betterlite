#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::key_repository::table::{TokenValue, TokenWrite};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::key_user_writes::{KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::tool_spend::RetryPause;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use crate::key_patch_fields::fixtures::database::TestDatabase;

#[derive(Default)]
struct RetryTrace {
    failures: AtomicUsize,
    waits: Mutex<Vec<Duration>>,
}

impl FailureSink for RetryTrace {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        self.failures.fetch_add(1, Ordering::SeqCst);
        Box::pin(ready(()))
    }
}

impl RetryPause for RetryTrace {
    fn pause(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.waits.lock().unwrap().push(delay);
        Box::pin(ready(()))
    }
}

impl JitterSource for RetryTrace {
    fn uniform_nanos(&self, upper_exclusive_nanos: u64) -> u64 {
        upper_exclusive_nanos.saturating_sub(1)
    }
}

pub(super) async fn writes(db: &TestDatabase) {
    let trace = RetryTrace::default();
    let session = db.prisma().writer.session().await.unwrap();
    let writer = KeyUserWrites {
        client: &session,
        ports: ports(&trace),
    };
    let outcome = writer
        .update_key(
            &SecretString::from("sk-live"),
            &TokenWrite(BTreeMap::from([(
                TokenColumn::Spend,
                TokenValue::Number(Decimal::from(3_u32)),
            )])),
        )
        .await
        .unwrap();
    assert_eq!(outcome.token.expose_secret(), hash_token("sk-live"));
    let returned = outcome.stored.unwrap().dict.unwrap();
    assert!(matches!(
        returned.get("object_permission"),
        Some(JsonData::Object(_))
    ));
    assert!(matches!(
        returned.get("settings_updated_at"),
        Some(JsonData::String(_))
    ));
    let stored = db.key_row(&hash_token("sk-live")).await.unwrap();
    assert_eq!(
        stored.get("spend"),
        Some(&JsonData::Number(serde_json::Number::from(3_u32)))
    );
    assert_eq!(trace.failures.load(Ordering::SeqCst), 0);
}

pub(super) async fn retries(db: &TestDatabase) {
    let trace = RetryTrace::default();
    let session = db.prisma().writer.session().await.unwrap();
    let writer = KeyUserWrites {
        client: &session,
        ports: ports(&trace),
    };
    writer
        .update_key(
            &SecretString::from("sk-fail"),
            &TokenWrite(BTreeMap::from([(
                TokenColumn::KeyAlias,
                TokenValue::Text(String::from("rejected")),
            )])),
        )
        .await
        .unwrap_err();
    assert_eq!(trace.failures.load(Ordering::SeqCst), 3);
    assert_eq!(
        *trace.waits.lock().unwrap(),
        [
            Duration::from_nanos(999_999_999),
            Duration::from_nanos(1_999_999_999)
        ]
    );
    let stored = db.key_row(&hash_token("sk-fail")).await.unwrap();
    assert_eq!(
        stored.get("key_alias"),
        Some(&JsonData::String(String::from("ok")))
    );
    assert_eq!(db.permission_count().await, 1);
}

fn ports(trace: &RetryTrace) -> WritePorts<'_> {
    WritePorts {
        clock: &SystemWriteClock,
        jitter: trace,
        pause: trace,
        sink: trace,
    }
}

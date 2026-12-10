#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Mutex;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::key_repository::table::{TokenValue, TokenWrite};
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::key_user_writes::{KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::tool_spend::TokioPause;
use betterlite_server_base::key_fields::decode::to_object;
use rstest::rstest;
use secrecy::SecretString;

use crate::key_patch_fields::fixtures::database::{SeedKey, TestDatabase};

#[derive(Default)]
struct Failures(Mutex<Vec<String>>);

impl FailureSink for Failures {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        self.0.lock().unwrap().push(event.error.to_string());
        Box::pin(ready(()))
    }
}

#[rstest]
#[case::policies("policies", r#"["stored-policy"]"#)]
#[case::organization("organization_id", r#""org-1""#)]
#[case::metadata("metadata", r#""{\"marker\":\"stored\"}""#)]
#[tokio::test]
async fn response_dump_and_token_removed(#[case] field: &str, #[case] expected_json: &str) {
    let database = TestDatabase::start().await;
    let connection = database.prisma().writer.session().await.unwrap();
    connection
        .batch_execute(
            r#"ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN policies TEXT[] DEFAULT '{}';
               ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN organization_id TEXT;"#,
        )
        .await
        .unwrap();
    database
        .seed_key(SeedKey {
            token: "stored-hash",
            key_alias: Some("before"),
            metadata: r#""{\"marker\":\"stored\"}""#,
            budget_id: None,
            team_id: None,
        })
        .await;
    database
        .execute(
            r#"UPDATE "LiteLLM_VerificationToken" SET policies = ARRAY['stored-policy'], organization_id = 'org-1' WHERE token = 'stored-hash'"#,
            &[],
        )
        .await;
    let failures = Failures::default();
    let jitter = SystemJitter::try_new().unwrap();
    let writer = KeyUserWrites {
        client: &connection,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter: &jitter,
            pause: &TokioPause,
            sink: &failures,
        },
    };
    let patch = TokenWrite(BTreeMap::from([(
        TokenColumn::KeyAlias,
        TokenValue::Text(String::from("after")),
    )]));
    let outcome = writer
        .update_key(&SecretString::from("stored-hash"), &patch)
        .await;
    let stored = database.key_row("stored-hash").await;
    drop(connection);
    database.close().await;

    let response = outcome.unwrap();
    let mut returned = to_object(&response.data.unwrap()).unwrap();
    returned.remove("token");
    let expected: JsonData = serde_json::from_str(expected_json).unwrap();
    assert!(failures.0.lock().unwrap().is_empty());
    assert_eq!(stored.unwrap().get(field), Some(&expected));
    assert!(!returned.contains_key("token"));
    assert_eq!(returned.get(field), Some(&expected));
}

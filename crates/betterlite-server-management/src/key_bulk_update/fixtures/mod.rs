use super::super::{
    BulkRuntime, error::BulkError, request::Item, rows::StoredKey, selection::Query,
};
use crate::key_patch_fields::Row;
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_mapping;
use betterlite_server_base::key_fields::bulk::BulkUpdateKeyResponse;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Runtime {
    pub(super) rows: Vec<StoredKey>,
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) deny: bool,
    pub(super) refetch_error: bool,
}

#[async_trait]
impl BulkRuntime for Runtime {
    async fn update(
        &self,
        item: &Item,
        existing: Option<LiteLLMVerificationToken>,
    ) -> Result<Row, BulkError> {
        let key = item.key.expose_secret();
        self.calls
            .lock()
            .unwrap()
            .push(format!("update:{key}:{}", existing.is_some()));
        if key.starts_with("fail") {
            return Err(BulkError::Http {
                status: 400,
                message: "rejected patch",
            });
        }
        Ok(BTreeMap::from([(
            String::from("ordinal"),
            serde_json::from_str(&self.calls.lock().unwrap().len().to_string()).unwrap(),
        )]))
    }
    async fn refetch(&self, key: &SecretString) -> Result<Option<Row>, BulkError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("refetch:{}", key.expose_secret()));
        if self.refetch_error {
            return Err(BulkError::Http {
                status: 500,
                message: "refetch failed",
            });
        }
        Ok(Some(
            serde_json::from_str(r#"{"token":"secret","key_alias":"after"}"#).unwrap(),
        ))
    }
    async fn select(&self, selection: Query<'_>) -> Result<Vec<StoredKey>, BulkError> {
        match selection {
            Query::Active { team_id, .. } => {
                self.calls.lock().unwrap().push(format!("active:{team_id}"));
            }
            Query::Explicit { team_id, hashes } => self
                .calls
                .lock()
                .unwrap()
                .push(format!("explicit:{team_id}:{}", hashes.join(","))),
        }
        Ok(self.rows.clone())
    }
    async fn authorize(&self, anchor: &LiteLLMVerificationToken) -> Result<(), BulkError> {
        self.calls.lock().unwrap().push(format!(
            "authorize:{}",
            anchor.token.as_ref().unwrap().expose_secret()
        ));
        if self.deny {
            return Err(BulkError::Http {
                status: 403,
                message: "not allowed",
            });
        }
        Ok(())
    }
}

pub(super) const PRINCIPAL: &str = r#"{"principal_type":"human","subject":"actor","auth_method":"api_key","roles":["platform_admin"]}"#;

mod postgres;
pub(super) use postgres::PostgresRuntime;
pub(super) mod native;

pub(super) fn stored(document: &str) -> StoredKey {
    let snapshot: Row = serde_json::from_str(document).unwrap();
    let row = decode_mapping(snapshot.clone()).unwrap();
    StoredKey { row, snapshot }
}

pub(super) fn assert_result_order(response: &BulkUpdateKeyResponse) {
    assert_eq!(response.total_requested, 5);
    assert_eq!(
        response
            .successful_updates
            .iter()
            .map(|entry| entry.key.expose_secret())
            .collect::<Vec<_>>(),
        ["z", "a", "z"]
    );
    assert_eq!(
        response
            .failed_updates
            .iter()
            .map(|entry| entry.key.expose_secret())
            .collect::<Vec<_>>(),
        ["fail-a", "fail-b"]
    );
}

pub(super) fn assert_snapshot(response: &BulkUpdateKeyResponse) {
    let snapshot = &response
        .failed_updates
        .first()
        .unwrap()
        .key_info
        .as_ref()
        .unwrap()
        .0;
    assert_eq!(
        snapshot.get("key_alias"),
        Some(&JsonData::String(String::from("before")))
    );
    assert!(!snapshot.contains_key("token"));
    assert!(!snapshot.contains_key("org_id"));
    assert_eq!(
        snapshot.get("organization_id"),
        Some(&JsonData::String(String::from("org")))
    );
    assert_eq!(
        snapshot.get("aliases"),
        Some(&JsonData::String(String::from(r#"{"alias":"model"}"#)))
    );
    assert!(response.failed_updates.last().unwrap().key_info.is_none());
}

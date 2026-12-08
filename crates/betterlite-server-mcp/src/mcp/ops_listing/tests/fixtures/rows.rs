#![cfg(test)]
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::rows::{CredentialRows, CredentialScope};
use std::collections::BTreeMap;
use std::future::{Future, poll_fn, ready};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
pub(super) struct Rows(pub Mutex<Option<String>>, pub AtomicUsize);
impl CredentialRows for Rows {
    fn find_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<JsonData>, McpTableError>> + Send {
        ready(Ok(self.0.lock().unwrap().as_ref().map(|value| {
            JsonData::Object(BTreeMap::from([
                ("user_id".to_owned(), JsonData::String(user_id.to_owned())),
                (
                    "server_id".to_owned(),
                    JsonData::String(server_id.to_owned()),
                ),
                ("credential_b64".to_owned(), JsonData::String(value.clone())),
            ]))
        })))
    }
    async fn find_credentials(
        &self,
        scope: CredentialScope<'_>,
    ) -> Result<Vec<JsonData>, McpTableError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        assert_eq!(scope, CredentialScope::User("user"));
        Ok(self
            .find_credential("user", "one")
            .await?
            .into_iter()
            .collect())
    }
    fn upsert_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
        credential_b64: &str,
    ) -> impl Future<Output = Result<(), McpTableError>> + Send {
        *self.0.lock().unwrap() = Some(credential_b64.to_owned());
        ready(Ok(()))
    }
    fn delete_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<(), McpTableError>> + Send {
        poll_fn(|_context| panic!("credential reads must not delete stored rows"))
    }
}

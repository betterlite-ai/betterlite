#![cfg(test)]

use super::super::byok::{CredentialRead as _, DatabaseRead};
use super::super::oauth::prefetch;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::rows::{CredentialRows, CredentialScope};
use betterlite_db::mcp_user_credentials::store::store_user_credential;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;
use std::future::{Future, poll_fn, ready};
use std::sync::Mutex;

struct Rows(Mutex<Option<String>>);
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

#[rstest]
#[case::oauth(r#"{"type":"oauth2","access_token":"oauth"}"#, Some("oauth"))]
#[case::malformed(r#"{"type":"oauth2","access_token":12}"#, None)]
#[case::plain("stored", None)]
#[tokio::test]
async fn encrypted_credential_reads(#[case] stored: &str, #[case] token: Option<&str>) {
    let rows = Rows(Mutex::new(None));
    let cipher = DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    store_user_credential(&rows, &cipher, "user", "one", stored)
        .await
        .unwrap();
    let database = DatabaseRead {
        rows: &rows,
        cipher: &cipher,
    };
    let credential = database.credential("user", "one").await.unwrap().unwrap();
    assert_eq!(credential.expose_secret(), stored);
    let credentials = prefetch(Some(&rows), &cipher, Some("user")).await;
    assert_eq!(credentials.len(), usize::from(token.is_some()));
    assert_eq!(
        credentials
            .get("one")
            .and_then(|value| value.access_token.as_ref())
            .map(ExposeSecret::expose_secret),
        token
    );
    assert!(
        prefetch::<Rows>(None, &cipher, Some("user"))
            .await
            .is_empty()
    );
    assert!(prefetch(Some(&rows), &cipher, None).await.is_empty());
}

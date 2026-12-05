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
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Mutex;

struct Rows(Mutex<Option<String>>);
impl CredentialRows for Rows {
    async fn find_credential(
        &self,
        user: &str,
        server: &str,
    ) -> Result<Option<JsonData>, McpTableError> {
        Ok(self.0.lock().unwrap().as_ref().map(|value| {
            JsonData::Object(BTreeMap::from([
                ("user_id".to_owned(), JsonData::String(user.to_owned())),
                ("server_id".to_owned(), JsonData::String(server.to_owned())),
                ("credential_b64".to_owned(), JsonData::String(value.clone())),
            ]))
        }))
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
    async fn upsert_credential(
        &self,
        _user: &str,
        _server: &str,
        sealed: &str,
    ) -> Result<(), McpTableError> {
        *self.0.lock().unwrap() = Some(sealed.to_owned());
        Ok(())
    }
    async fn delete_credential(&self, _user: &str, _server: &str) -> Result<(), McpTableError> {
        self.0.lock().unwrap().take();
        Ok(())
    }
}

#[tokio::test]
async fn encrypted_credential_reads() {
    let rows = Rows(Mutex::new(None));
    let cipher = DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    store_user_credential(&rows, &cipher, "user", "one", "stored")
        .await
        .unwrap();
    let database = DatabaseRead {
        rows: &rows,
        cipher: &cipher,
    };
    assert_eq!(
        database
            .credential("user", "one")
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "stored"
    );
    store_user_credential(
        &rows,
        &cipher,
        "user",
        "one",
        r#"{"type":"oauth2","access_token":"oauth"}"#,
    )
    .await
    .unwrap();
    let credentials = prefetch(Some(&rows), &cipher, Some("user")).await;
    assert_eq!(
        credentials
            .get("one")
            .unwrap()
            .access_token
            .as_ref()
            .unwrap()
            .expose_secret(),
        "oauth"
    );
    assert!(
        prefetch::<Rows>(None, &cipher, Some("user"))
            .await
            .is_empty()
    );
    assert!(prefetch(Some(&rows), &cipher, None).await.is_empty());
    store_user_credential(
        &rows,
        &cipher,
        "user",
        "one",
        r#"{"type":"oauth2","access_token":12}"#,
    )
    .await
    .unwrap();
    assert!(
        prefetch(Some(&rows), &cipher, Some("user"))
            .await
            .is_empty()
    );
}

#![cfg(test)]
use super::super::TokenResolver;
use crate::mcp::outbound_credentials::WallClock;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::mcp_user_credentials::rows::{CredentialRows, CredentialScope};
use betterlite_db::mcp_user_credentials::types::{CredentialError, OAuthCredentialPayload};
use betterlite_db::oauth_token_resolution::ports::{
    TokenEndpointPost, TokenRequest, TokenRequestBuilder, TokenResponse,
};
use betterlite_db::oauth_token_resolution::{EnforceRequest, OauthBindingPort};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::server_record::MCPServer;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Fake {
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) fail: bool,
    pub(super) stored: Mutex<Option<JsonData>>,
}
impl Fake {
    pub(super) fn resolver(&self) -> TokenResolver<'_, Self, Self, Self> {
        TokenResolver {
            binding: self,
            builder: self,
            post: self,
            clock: self,
            buffer_seconds: 60,
        }
    }
}
impl WallClock for Fake {
    fn now(&self) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
}
impl CredentialRows for Fake {
    async fn find_credential(
        &self,
        user: &str,
        id: &str,
    ) -> Result<Option<JsonData>, McpTableError> {
        self.calls.lock().unwrap().push(format!("get:{user}:{id}"));
        if self.fail {
            Err(table_error())
        } else {
            Ok(Some(
                self.stored.lock().unwrap().clone().unwrap_or_else(row),
            ))
        }
    }
    async fn find_credentials(
        &self,
        scope: CredentialScope<'_>,
    ) -> Result<Vec<JsonData>, McpTableError> {
        let CredentialScope::User(user) = scope else {
            panic!("expected user credentials")
        };
        self.calls.lock().unwrap().push(format!("list:{user}"));
        if self.fail {
            Err(table_error())
        } else {
            Ok(vec![row()])
        }
    }
    async fn upsert_credential(
        &self,
        user: &str,
        id: &str,
        text: &str,
    ) -> Result<(), McpTableError> {
        let saved = JsonData::Object(BTreeMap::from([
            ("server_id".to_owned(), JsonData::String(id.to_owned())),
            (
                "credential_b64".to_owned(),
                JsonData::String(text.to_owned()),
            ),
        ]));
        *self.stored.lock().unwrap() = Some(saved);
        self.calls.lock().unwrap().push(format!("save:{user}:{id}"));
        Ok(())
    }
    async fn delete_credential(&self, user: &str, id: &str) -> Result<(), McpTableError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("delete:{user}:{id}"));
        Ok(())
    }
}
impl OauthBindingPort for Fake {
    type Server = MCPServer;
    type Ownership = SecretString;
    type Denied = Infallible;
    async fn enforce(
        &self,
        request: &EnforceRequest<'_, MCPServer, SecretString>,
    ) -> Result<Option<String>, Infallible> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("enforce:{}", request.user_id.unwrap()));
        Ok(None)
    }
    async fn proof_matches(&self, _server: &MCPServer, _user: &str, _proof: Option<&str>) -> bool {
        true
    }
}
impl TokenRequestBuilder<MCPServer> for Fake {
    type Error = Infallible;
    fn token_request(&self, record: &MCPServer) -> Result<TokenRequest, Infallible> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("build:{}", record.fields.server_id));
        Ok(TokenRequest {
            headers: BTreeMap::new(),
            body: BTreeMap::new(),
        })
    }
}
impl TokenEndpointPost for Fake {
    type Error = Infallible;
    async fn post_token(
        &self,
        url: &str,
        _headers: &BTreeMap<String, SecretString>,
        _form: &BTreeMap<String, SecretString>,
    ) -> Result<TokenResponse, Infallible> {
        self.calls.lock().unwrap().push(format!("post:{url}"));
        Ok(BTreeMap::from([(
            "access_token".to_owned(),
            JsonValue::String("test-refreshed".to_owned()),
        )]))
    }
}
pub(super) fn payload() -> OAuthCredentialPayload {
    serde_json::from_str(r#"{"access_token":"test-token","refresh_token":"test-refresh"}"#).unwrap()
}
pub(super) fn server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"test-id","name":"test-name","transport":"http","auth_type":"oauth2","token_url":"https://test.example/token"}"#).unwrap()
}
pub(super) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("test-salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}
fn row() -> JsonData {
    JsonData::Object(BTreeMap::from([
        (
            "server_id".to_owned(),
            JsonData::String("test-id".to_owned()),
        ),
        (
            "credential_b64".to_owned(),
            JsonData::String(STANDARD.encode(serde_json::to_string(&payload()).unwrap())),
        ),
    ]))
}
pub(super) fn no_database() -> CredentialError {
    CredentialError::Table(McpTableError::Database(DbError::NoDbConnected))
}
pub(super) fn table_error() -> McpTableError {
    McpTableError::MissingServerId
}

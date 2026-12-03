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
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, Ready, ready};
use std::sync::{Mutex, PoisonError};

#[derive(Default)]
pub(super) struct Fake {
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) fail: bool,
    pub(super) deny_binding: bool,
    pub(super) stored: Mutex<Option<JsonData>>,
}
impl Fake {
    fn store_reply<T>(&self, event: String, value: T) -> Ready<Result<T, McpTableError>> {
        self.calls.lock().unwrap().push(event);
        ready(if self.fail {
            Err(table_error())
        } else {
            Ok(value)
        })
    }
    fn stored_reply(&self, event: String) -> Ready<Result<Option<JsonData>, McpTableError>> {
        let value = self.stored.lock().unwrap().clone().unwrap_or_else(row);
        self.store_reply(event, Some(value))
    }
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
    fn find_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<JsonData>, McpTableError>> + Send {
        self.stored_reply(format!("get:{user_id}:{server_id}"))
    }
    fn find_credentials(
        &self,
        scope: CredentialScope<'_>,
    ) -> impl Future<Output = Result<Vec<JsonData>, McpTableError>> + Send {
        let CredentialScope::User(user) = scope else {
            panic!("expected user credentials")
        };
        self.store_reply(format!("list:{user}"), vec![row()])
    }
    fn upsert_credential(
        &self,
        user_id: &str,
        server_id: &str,
        credential_b64: &str,
    ) -> impl Future<Output = Result<(), McpTableError>> + Send {
        let saved = JsonData::Object(BTreeMap::from([
            (
                "server_id".to_owned(),
                JsonData::String(server_id.to_owned()),
            ),
            (
                "credential_b64".to_owned(),
                JsonData::String(credential_b64.to_owned()),
            ),
        ]));
        *self.stored.lock().unwrap() = Some(saved);
        self.store_reply(format!("save:{user_id}:{server_id}"), ())
    }
    fn delete_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<(), McpTableError>> + Send {
        self.store_reply(format!("delete:{user_id}:{server_id}"), ())
    }
}
impl OauthBindingPort for Fake {
    type Server = MCPServer;
    type Ownership = SecretString;
    type Denied = Infallible;
    fn enforce(
        &self,
        request: &EnforceRequest<'_, MCPServer, SecretString>,
    ) -> impl Future<Output = Result<Option<String>, Infallible>> + Send {
        assert_eq!(request.server.fields.server_id, "test-id");
        assert_eq!(request.grant_type, "refresh_token");
        assert_eq!(request.ownership.unwrap().expose_secret(), "test-refresh");
        assert!(request.token_response.contains_key("access_token"));
        self.calls
            .lock()
            .unwrap()
            .push(format!("enforce:{}", request.user_id.unwrap()));
        ready(Ok(Some("test-refreshed-proof".to_owned())))
    }
    fn proof_matches(
        &self,
        server: &MCPServer,
        user_id: &str,
        stored_proof: Option<&str>,
    ) -> impl Future<Output = bool> + Send {
        self.calls.lock().unwrap().push(format!(
            "proof:{user_id}:{}:{stored_proof:?}",
            server.fields.server_id
        ));
        ready(!self.deny_binding)
    }
}
impl TokenRequestBuilder<MCPServer> for Fake {
    type Error = Infallible;
    fn token_request(&self, server: &MCPServer) -> Result<TokenRequest, Infallible> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("build:{}", server.fields.server_id));
        Ok(TokenRequest {
            headers: BTreeMap::new(),
            body: BTreeMap::new(),
        })
    }
}
impl TokenEndpointPost for Fake {
    type Error = Infallible;
    fn post_token(
        &self,
        url: &str,
        headers: &BTreeMap<String, SecretString>,
        form: &BTreeMap<String, SecretString>,
    ) -> impl Future<Output = Result<TokenResponse, Infallible>> + Send {
        assert_eq!(headers["Accept"].expose_secret(), "application/json");
        assert_eq!(form["refresh_token"].expose_secret(), "test-refresh");
        self.calls.lock().unwrap().push(format!("post:{url}"));
        ready(Ok(BTreeMap::from([(
            "access_token".to_owned(),
            JsonValue::String("test-refreshed".to_owned()),
        )])))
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

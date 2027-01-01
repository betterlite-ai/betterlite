mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::oauth_token_resolution::{EnforceRequest, OauthBindingPort};
use betterlite_mcp::oauth_identity_binding::enforce::IdentityBinder;
use betterlite_mcp::oauth_identity_binding::jwks::IssuerJwks;
use betterlite_mcp::oauth_identity_binding::proof::credential_binding_matches;
use betterlite_mcp::oauth_identity_binding::{
    ActiveUserEmail, BindingDenied, CredentialReadError, JsonGet, JsonGetError, RefreshOwnership,
    StoredOAuthCredential, UserCredentialStore,
};
use betterlite_mcp::server_record::{MCPOAuthIdentityBinding, MCPServer};
use chrono::Utc;

use crate::app::mcp::identity::Callers;
use crate::app::mcp::identity::subjects::{Credentials, Documents};

pub struct Binding {
    pub jwks: Arc<IssuerJwks<Documents>>,
    pub users: Option<Arc<Callers>>,
    pub credentials: Arc<Credentials>,
}

impl ActiveUserEmail for &Binding {
    async fn active_user_email(&self, user_id: &str) -> Option<String> {
        self.users.as_ref()?.active_user_email(user_id).await
    }
}

impl UserCredentialStore for &Binding {
    async fn oauth_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<StoredOAuthCredential>, CredentialReadError> {
        self.credentials.oauth_credential(user_id, server_id).await
    }
}

// IdentityBinder owns its JsonGet. Resolve both discovery and keys through McpIdentity's one cache.
struct IssuerDocuments<'call> {
    shared: &'call IssuerJwks<Documents>,
    binding: &'call MCPOAuthIdentityBinding,
}

impl JsonGet for IssuerDocuments<'_> {
    async fn get_json(&self, url: &str) -> Result<JsonValue, JsonGetError> {
        let direct = self
            .binding
            .jwks_url
            .as_deref()
            .filter(|value| !value.is_empty());
        // The issuer identifies the local key source when the shared lookup owns discovery.
        let source = direct.unwrap_or(&self.binding.issuer);
        let (field, value) = if url == source {
            let keys = self
                .shared
                .issuer_keys(self.binding)
                .await
                .map_err(|error| JsonGetError {
                    message: error.to_string(),
                })?;
            ("keys", JsonValue::Array(keys))
        } else {
            ("jwks_uri", JsonValue::String(source.to_owned()))
        };
        Ok(JsonValue::Object(BTreeMap::from([(
            field.to_owned(),
            value,
        )])))
    }
}

impl OauthBindingPort for Binding {
    type Server = MCPServer;
    type Ownership = RefreshOwnership;
    type Denied = BindingDenied;

    async fn enforce(
        &self,
        request: &EnforceRequest<'_, MCPServer, RefreshOwnership>,
    ) -> Result<Option<String>, BindingDenied> {
        let Some(binding) = request.server.fields.oauth_identity_binding.as_ref() else {
            return Ok(None);
        };
        let documents = IssuerDocuments {
            shared: &self.jwks,
            binding,
        };
        let keys = IssuerJwks::new(documents, Arc::new(Utc::now));
        let binder = IdentityBinder::new(keys, self, self, Arc::new(Utc::now));
        binder.enforce(request).await
    }

    async fn proof_matches(
        &self,
        server: &MCPServer,
        user_id: &str,
        stored_proof: Option<&str>,
    ) -> bool {
        let Some(binding) = server.fields.oauth_identity_binding.as_ref() else {
            return false;
        };
        credential_binding_matches(
            &self,
            binding,
            user_id,
            &server.fields.server_id,
            stored_proof,
        )
        .await
    }
}

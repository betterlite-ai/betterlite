use super::BridgePrep;
use crate::mcp::active_subjects::SubjectStore;
use crate::mcp::active_subjects::key_reload::ActiveKeyReload as _;
use crate::mcp::active_subjects::presented_key::litellm_key_from_request;
use crate::mcp::credential_write::jwt::resolve_jwt_auth;
use crate::mcp::credential_write::{AuthRequest, JwtAdmission, ResolvedRequestAuth};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::credential::is_jwt;
use betterlite_mcp::bridge_credentials::envelope_keys_from_master_key;
use betterlite_mcp::bridge_mint::error::{BridgeMintError, mint_error_from_failure};
use betterlite_mcp::bridge_mint::finish::BridgeMintReady;
use betterlite_mcp::envelope::{EnvelopeIdentity, models::SubjectType};
use http::{HeaderMap, Method};
use secrecy::{ExposeSecret as _, SecretString};
use std::future::Future;
mod tests;

pub trait MintPreparation {
    fn prepare_bridge_mint(
        &self,
        headers: &HeaderMap,
        server_id: &str,
        bridge_identity: Option<&str>,
    ) -> impl Future<Output = Result<BridgeMintReady, BridgeMintError>> + Send;
}
impl<S: SubjectStore, J: JwtAdmission> MintPreparation for BridgePrep<S, J> {
    async fn prepare_bridge_mint(
        &self,
        headers: &HeaderMap,
        server_id: &str,
        bridge_identity: Option<&str>,
    ) -> Result<BridgeMintReady, BridgeMintError> {
        let master = self
            .settings
            .master_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty())
            .ok_or(BridgeMintError::NotConfigured)?;
        let keys = envelope_keys_from_master_key(master)
            .map_err(|_error| BridgeMintError::NotConfigured)?;
        let (subject_type, subject) = if let Some(user) = bridge_identity {
            (SubjectType::UserId, user.to_owned())
        } else {
            (SubjectType::KeyHash, key_subject(self, headers).await?)
        };
        Ok(BridgeMintReady {
            identity: EnvelopeIdentity {
                server_id: server_id.to_owned(),
                subject_type,
                subject,
            },
            keys,
        })
    }
}
async fn key_subject<S: SubjectStore, J: JwtAdmission>(
    prep: &BridgePrep<S, J>,
    headers: &HeaderMap,
) -> Result<String, BridgeMintError> {
    let presented = litellm_key_from_request(headers);
    if is_jwt(presented.as_deref()) {
        if prep.settings.jwt_client_field_set {
            return Err(BridgeMintError::JwtClientPolicyUnsupported);
        }
        let token = SecretString::from(presented.ok_or(BridgeMintError::NoIdentity)?);
        let request = AuthRequest {
            headers,
            method: &Method::POST,
            write_route: None,
        };
        let Some(ResolvedRequestAuth::Key(key)) =
            resolve_jwt_auth(&prep.subjects, &prep.jwt, &token, request).await
        else {
            return Err(BridgeMintError::NoIdentity);
        };
        key_identity(&key)
            .token_hash
            .filter(|hash| !hash.is_empty())
            .map(str::to_owned)
            .ok_or(BridgeMintError::NoIdentity)
    } else {
        prep.subjects
            .resolve_active_key(headers)
            .await
            .map(|resolved| resolved.key_hash)
            .map_err(mint_error_from_failure)
    }
}

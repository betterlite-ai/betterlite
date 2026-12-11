use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::ClaimsVerification;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_verification::errors::into_proxy_exception;
use betterlite_auth::jwt_verification::source::PublicKeySource;
use betterlite_auth::jwt_verification::verifier::JwtVerifier;
use betterlite_auth::resolved_key::credential::is_jwt;
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use super::settings::ClaimSettings;

// authenticate_jwt: the OIDC UserInfo document for an opaque access token, the verified JWT claims otherwise.
#[async_trait]
pub trait Authenticator: Send + Sync {
    async fn authenticate(&self, token: &SecretString) -> Result<VerifiedClaims, Box<AuthFailure>>;

    fn managed_issuer_trusted(&self, claims: &VerifiedClaims) -> bool;
}

pub struct JwtAuthentication {
    pub verifier: Arc<JwtVerifier>,
    pub source: Arc<dyn PublicKeySource>,
    pub settings: ClaimSettings,
    pub oidc_userinfo_enabled: bool,
}

#[async_trait]
impl Authenticator for JwtAuthentication {
    async fn authenticate(&self, token: &SecretString) -> Result<VerifiedClaims, Box<AuthFailure>> {
        let presented = token.expose_secret();
        let claims = if self.oidc_userinfo_enabled && !is_jwt(Some(presented)) {
            let userinfo = self
                .verifier
                .get_oidc_userinfo(presented)
                .await
                .map_err(authentication_failure)?;
            document(&userinfo)?
        } else {
            self.verifier
                .auth_jwt(presented, self.source.as_ref())
                .await
                .map_err(|error| {
                    Box::new(AuthFailure::Proxy {
                        exception: into_proxy_exception(&error),
                        invalid_virtual_key: false,
                    })
                })?
        };
        Ok(VerifiedClaims::new(
            claims,
            self.settings.auth.clone(),
            self.settings.trusted_issuers.clone(),
        ))
    }

    // managed_issuer_is_trusted over the token's own iss claim: an absent or non-text claim trusts nothing.
    fn managed_issuer_trusted(&self, claims: &VerifiedClaims) -> bool {
        let Some(issuer) = claims.as_ref().json.get("iss") else {
            return false;
        };
        let Ok(text) = serde_json::to_string(issuer) else {
            return false;
        };
        let Ok(claimed) = serde_json::from_str::<Json>(&text) else {
            return false;
        };
        self.verifier.managed_issuer_is_trusted(&claimed)
    }
}

// B875's mapping pre-check runs over the same authenticator the backend does not rebuild.
pub struct VerificationPort(pub Arc<dyn Authenticator>);

#[async_trait]
impl ClaimsVerification for VerificationPort {
    async fn verify(&self, token: &SecretString) -> Result<VerifiedClaims, AuthFailure> {
        self.0.authenticate(token).await.map_err(|failure| *failure)
    }
}

fn authentication_failure(error: impl std::fmt::Display) -> Box<AuthFailure> {
    Box::new(AuthFailure::Other {
        message: error.to_string(),
        param: None,
    })
}

fn document<T: serde::Serialize + ?Sized>(value: &T) -> Result<TypedValue, Box<AuthFailure>> {
    let text = serde_json::to_string(value).map_err(authentication_failure)?;
    serde_json::from_str(&text).map_err(authentication_failure)
}

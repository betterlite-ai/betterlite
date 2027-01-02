#![cfg(test)]

use std::sync::Arc;

use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, SourceFailure,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_foundry::chat::sources::NoSources;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::ocr_wiring::azure::TokenGrant;

pub(super) struct Issuer;

type Provider<'call> = Result<Arc<dyn CallableTokenProvider + 'call>, SourceFailure>;

impl CredentialSources for Issuer {
    fn client_secret<'call>(&'call self, record: &ClientSecretRecord) -> Provider<'call> {
        assert_eq!(record.tenant_id, "tenant");
        assert_eq!(record.client_id, "client");
        if record.client_secret.expose_secret() == "blocked" {
            return Err(SourceFailure {
                class: "AuthenticationError".to_owned(),
                message: "invalid grant".to_owned(),
                status: Some(401),
            });
        }
        let valid = record.client_secret.expose_secret() == "good";
        Ok(Arc::new(TokenGrant(move || {
            valid.then(|| SecretString::from("issued"))
        })))
    }

    fn sdk_refresh<'call>(&'call self, scope: &str) -> Provider<'call> {
        NoSources.sdk_refresh(scope)
    }

    fn username_password<'call>(&'call self, record: &UsernamePasswordRecord) -> Provider<'call> {
        NoSources.username_password(record)
    }

    fn default_credential<'call>(
        &'call self,
        scope: &'call str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'call>> {
        NoSources.default_credential(scope)
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        NoSources.oidc(input)
    }
}

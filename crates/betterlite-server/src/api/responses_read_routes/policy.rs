use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::responses_id_security::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_core::api::responses_id_security::{ResponsesCall, ResponsesIdSecurity};
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use indexmap::IndexMap;

// the two Responses ID security entry points these routes call, behind a seam a route test can answer without a cipher
pub(crate) trait ResponsesIdPolicy: Send + Sync {
    fn authorize(
        &self,
        call: ResponsesCall,
        data: &mut IndexMap<String, Json>,
        principal: &Principal,
    ) -> Result<(), ResponsesIdSecurityError>;

    fn encrypt(
        &self,
        response: &mut ResponsesApiResponse,
        principal: &Principal,
    ) -> Result<(), ResponsesIdSecurityError>;
}

pub(crate) struct IdSecurity<N, D> {
    settings: Settings,
    cipher: Arc<StoredCipher<N, D>>,
}

impl<N, D> IdSecurity<N, D> {
    pub(crate) const fn new(settings: Settings, cipher: Arc<StoredCipher<N, D>>) -> Self {
        Self { settings, cipher }
    }
}

impl<N, D> ResponsesIdPolicy for IdSecurity<N, D>
where
    N: NonceSource + Send + Sync + 'static,
    D: SecretDiagnostics + Send + Sync + 'static,
{
    fn authorize(
        &self,
        call: ResponsesCall,
        data: &mut IndexMap<String, Json>,
        principal: &Principal,
    ) -> Result<(), ResponsesIdSecurityError> {
        let policy = ResponsesIdSecurity {
            settings: &self.settings,
            cipher: &self.cipher,
            limits: ApiLimits::default(),
        };
        policy.authorize_call(Some(call), data, principal).map(drop)
    }

    fn encrypt(
        &self,
        response: &mut ResponsesApiResponse,
        principal: &Principal,
    ) -> Result<(), ResponsesIdSecurityError> {
        let policy = ResponsesIdSecurity {
            settings: &self.settings,
            cipher: &self.cipher,
            limits: ApiLimits::default(),
        };
        policy.encrypt_response(response, principal)
    }
}

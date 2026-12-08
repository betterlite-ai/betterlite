use betterlite_db::identity_rows::Payload;

use crate::jwt_claims::TypedValue;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::identity::IdentityClaims as _;
use crate::jwt_claims::settings::JwtAuthSettings;

// The claims B762 verified, with the field settings B760 reads them through.
#[derive(Clone, Debug)]
pub struct VerifiedClaims {
    claims: TypedValue,
    settings: JwtAuthSettings,
    trusted_issuers: Vec<String>,
}

impl VerifiedClaims {
    #[must_use]
    pub const fn new(
        claims: TypedValue,
        settings: JwtAuthSettings,
        trusted_issuers: Vec<String>,
    ) -> Self {
        Self {
            claims,
            settings,
            trusted_issuers,
        }
    }

    #[must_use]
    pub const fn document(&self) -> &TypedValue {
        &self.claims
    }

    #[must_use]
    pub fn payload(&self) -> Payload {
        serde_json::from_value(self.claims.json.clone()).unwrap_or_default()
    }

    #[must_use]
    pub fn user_id(&self) -> Option<String> {
        self.view().user_id(None).ok().flatten()
    }

    #[must_use]
    pub fn user_email(&self) -> Option<String> {
        self.view().user_email(None).ok().flatten()
    }

    fn view(&self) -> JwtClaims<'_> {
        JwtClaims {
            claims: self.claims.clone(),
            settings: &self.settings,
            trusted_issuers: &self.trusted_issuers,
        }
    }
}

use crate::jwt_claims::TypedValue;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::settings::JwtAuthSettings;

// The claims B762 verified, with the field settings B760 reads them through.
#[derive(Clone, Debug)]
pub struct VerifiedClaims {
    pub(super) claims: TypedValue,
    pub(super) settings: JwtAuthSettings,
    pub(super) trusted_issuers: Vec<String>,
}

impl AsRef<TypedValue> for VerifiedClaims {
    fn as_ref(&self) -> &TypedValue {
        &self.claims
    }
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
    pub fn view(&self) -> JwtClaims<'_> {
        JwtClaims {
            claims: self.claims.clone(),
            settings: &self.settings,
            trusted_issuers: &self.trusted_issuers,
        }
    }
}

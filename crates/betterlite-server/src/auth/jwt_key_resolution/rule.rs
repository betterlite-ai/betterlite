use std::sync::Arc;

use betterlite_auth::jwt_key_resolution::ports::{RegistrationIdentity, Resolution};
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_paths::paths::Document;

use crate::auth::auth_identity::AuthContext;
use crate::state::jwt_key_resolution::Services;

#[derive(Clone, Debug)]
pub struct JwtKeyResolutionRule;

// The verified claims and validated identity B053/B877 hand over after JWT policy has passed, plus the managed-agent fact B875 detects.
#[derive(Clone, Debug)]
pub struct JwtKeyResolutionClaims {
    pub claims: Document,
    pub identity: RegistrationIdentity,
    pub managed_agent: bool,
}

#[derive(Clone, Debug)]
pub struct JwtKeyResolutionStageInput {
    pub context: AuthContext,
    pub claims: Document,
    pub identity: RegistrationIdentity,
    pub managed_agent: bool,
    pub settings: Settings,
    pub services: Arc<Services>,
    pub resolution: Option<Resolution>,
}

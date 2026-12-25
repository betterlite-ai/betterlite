use std::sync::Arc;

use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_auth::jwt_provisioning::ProvisioningRequest;
use betterlite_auth::jwt_provisioning::objects::Objects;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_paths::paths::Document;

use crate::auth::auth_identity::AuthContext;
use crate::state::jwt_provisioning::Services;

#[derive(Clone, Debug)]
pub struct JwtProvisioningRule;

// The verified claims, their handler settings and the selected team B877 hands over once JWT policy has passed.
#[derive(Clone, Debug)]
pub struct JwtProvisioningClaims {
    pub claims: Document,
    pub settings: JwtAuthSettings,
    pub trusted_issuers: Vec<String>,
    pub request: ProvisioningRequest,
}

#[derive(Clone, Debug)]
pub struct JwtProvisioningStageInput {
    pub context: AuthContext,
    pub claims: Document,
    pub claims_settings: JwtAuthSettings,
    pub trusted_issuers: Vec<String>,
    pub request: ProvisioningRequest,
    pub settings: Settings,
    pub services: Arc<Services>,
    pub objects: Option<Objects>,
}

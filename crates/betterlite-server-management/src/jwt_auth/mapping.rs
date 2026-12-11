use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{
    AuthError, JwtKeyMapping, MappingOutcome, PendingAutoRegister, RegistrationIdentity,
};
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::jwt_key_resolution::lookup::resolve_jwt_to_virtual_key;
use betterlite_auth::jwt_key_resolution::pending::PendingAutoRegister as ResolutionPending;
use betterlite_auth::jwt_key_resolution::ports::{
    AutoRegisterDependencies, KeyCreator, LookupDependencies, MappingCache, MappingWrite,
    RegistrationIdentity as ResolutionIdentity, Resolution,
};
use betterlite_auth::jwt_key_resolution::register::auto_register_jwt_mapping;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::Settings;

// B766's claim-to-key lookup and after-policy registration behind B875's one mapping port.
pub struct Mapping {
    pub settings: Arc<Settings>,
    pub source: Option<Arc<dyn JwtMappingSource>>,
    pub cache: Arc<dyn MappingCache>,
    pub identity: Arc<dyn MasterKeyResolver>,
    pub keys: Arc<dyn KeyCreator>,
    pub mappings: Arc<dyn MappingWrite>,
}

#[async_trait]
impl JwtKeyMapping for Mapping {
    async fn resolve(&self, claims: &VerifiedClaims) -> Result<MappingOutcome, AuthError> {
        let lookup = LookupDependencies {
            settings: &self.settings,
            source: self.source.as_deref(),
            cache: self.cache.as_ref(),
            identity: self.identity.as_ref(),
        };
        let resolution = resolve_jwt_to_virtual_key(claims.as_ref(), &lookup)
            .await
            .map_err(AuthError::Failure)?;
        Ok(match resolution {
            Resolution::Key(key) => MappingOutcome::Mapped(key),
            Resolution::Pending(pending) => {
                MappingOutcome::Pending(Box::new(dispatch_pending(&pending)))
            }
            Resolution::Fallback => MappingOutcome::NoMapping,
        })
    }

    async fn remember_proxy_admin(
        &self,
        cache_key: &str,
        value: &str,
        ttl: f64,
    ) -> Result<(), AuthError> {
        self.cache
            .set(cache_key, value, ttl)
            .await
            .map_err(AuthError::Failure)
    }

    async fn register_after_policy(
        &self,
        pending: &PendingAutoRegister,
        identity: RegistrationIdentity<'_>,
    ) -> Result<Option<UserAPIKeyAuth>, AuthError> {
        let registration = AutoRegisterDependencies {
            settings: &self.settings,
            source: self.source.as_deref(),
            cache: self.cache.as_ref(),
            identity: self.identity.as_ref(),
            keys: self.keys.as_ref(),
            mappings: self.mappings.as_ref(),
        };
        let pending = ResolutionPending {
            claim_field: pending.claim_field.clone(),
            claim_value: pending.claim_value.clone(),
            cache_key: pending.cache_key.clone(),
            jwt_issuer: pending.jwt_issuer.clone(),
        };
        let identity = ResolutionIdentity {
            team_id: identity.team_id.map(str::to_owned),
            user_id: identity.user_id.map(str::to_owned),
            org_id: identity.org_id.map(str::to_owned),
            end_user_id: identity.end_user_id.map(str::to_owned),
            agent_id: identity.agent_id.map(str::to_owned),
        };
        let key = auto_register_jwt_mapping(&pending, &identity, &registration)
            .await
            .map_err(AuthError::Failure)?;
        Ok(Some(*key))
    }
}

fn dispatch_pending(pending: &ResolutionPending) -> PendingAutoRegister {
    PendingAutoRegister {
        claim_field: pending.claim_field.clone(),
        claim_value: pending.claim_value.clone(),
        cache_key: pending.cache_key.clone(),
        jwt_issuer: pending.jwt_issuer.clone(),
    }
}

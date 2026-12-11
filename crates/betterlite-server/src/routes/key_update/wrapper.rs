use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server_management::management_effects::eviction::ManagementCacheEviction;
use betterlite_server_management::management_effects::wrapper::{
    ManagementDeps, NoEffects, no_effect_deps,
};

use crate::state::auth_key_lookup::KeyRuntime;

pub(super) struct UpdateCache<'cache> {
    pub(super) runtime: Option<&'cache KeyRuntime>,
}

impl ManagementCacheEviction for UpdateCache<'_> {
    fn delete_cache(&self, key: &str) -> Result<(), Self::Error> {
        if let Some(runtime) = self.runtime {
            runtime.cache.delete_cache(key)?;
        }
        Ok(())
    }

    type Error = AuthCacheError;
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn management_deps<'deps>(
    auth: &'deps UserAPIKeyAuth,
    cache: &'deps UpdateCache<'deps>,
    body: &'deps RequestBodySettings,
    limits: &'deps ApiLimits,
    no_effects: &'deps NoEffects,
) -> ManagementDeps<'deps, NoEffects, NoEffects, UpdateCache<'deps>> {
    let defaults = no_effect_deps(body, limits, no_effects, auth);
    ManagementDeps {
        alert: defaults.alert,
        span: defaults.span,
        cache,
        default_auth: auth,
        clock: defaults.clock,
    }
}

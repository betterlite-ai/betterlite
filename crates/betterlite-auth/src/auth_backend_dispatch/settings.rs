use betterlite_config::sections::jwt_settings::records::RoutingOverride;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth_headers::mode::{SelectedValidator, select_mode};
use crate::dev_auth_mode::AuthModeFlags;

const DEFAULT_MAPPING_TTL_SECONDS: f64 = 300.0;

// The three switches, the mapping switch and the cache TTL this stage reads; config.sections.jwt_settings owns the TTL.
#[derive(Clone, Copy, Debug)]
pub struct DispatchSettings {
    pub flags: AuthModeFlags,
    pub mapping_configured: bool,
    pub mapping_ttl: f64,
}

impl Default for DispatchSettings {
    fn default() -> Self {
        Self {
            flags: AuthModeFlags::default(),
            mapping_configured: false,
            mapping_ttl: DEFAULT_MAPPING_TTL_SECONDS,
        }
    }
}

impl DispatchSettings {
    #[must_use]
    pub const fn any_enabled(&self) -> bool {
        self.flags.enable_jwt_auth.0
            || self.flags.enable_oauth2_auth.0
            || self.flags.enable_oauth2_proxy_auth.0
    }

    #[must_use]
    pub fn select(
        &self,
        token: Option<&SecretString>,
        route: &str,
        overrides: Option<&[RoutingOverride]>,
    ) -> SelectedValidator {
        let presented = token.map_or("", |credential| credential.expose_secret());
        select_mode(presented, route, self.flags, overrides)
    }
}

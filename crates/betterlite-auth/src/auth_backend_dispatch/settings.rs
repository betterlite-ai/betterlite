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

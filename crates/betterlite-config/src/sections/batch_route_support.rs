mod tests;

use crate::sections::resource_sdk_settings;

// the fallback and managed-file routes read the same litellm_settings and environment keys as the SDK resource settings
pub type Raw = resource_sdk_settings::Raw;
pub type Settings = resource_sdk_settings::Settings;

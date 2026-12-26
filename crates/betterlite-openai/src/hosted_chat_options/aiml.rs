use crate::host_model_identity::defaults::HostDefaults;
// AIML's chat arm has no default key, and the router attempt reads only AIML_API_KEY, never the image-side AIMLAPI_KEY
pub const CHAT_DEFAULTS: HostDefaults = HostDefaults {
    base: "https://api.aimlapi.com/v1",
    key: None,
};

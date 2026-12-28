use crate::host_model_identity::defaults::HostDefaults;

pub const DEFAULT_API_BASE: &str = "https://api.deepseek.com/beta";

// the DeepSeek arm has no default key
pub const DEFAULTS: HostDefaults = HostDefaults {
    base: DEFAULT_API_BASE,
    key: None,
};

const COMPLETIONS_SUFFIX: &str = "/chat/completions";

#[must_use]
pub fn complete_url(api_base: Option<&str>) -> String {
    let base = api_base
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_API_BASE);
    if base.ends_with(COMPLETIONS_SUFFIX) {
        return base.to_owned();
    }
    format!("{base}{COMPLETIONS_SUFFIX}")
}

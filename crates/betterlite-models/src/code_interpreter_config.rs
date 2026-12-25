use serde::Deserialize;

// CodeInterpreterInterceptionConfig from LiteLLM's types: every key optional, enabled defaulting to true
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InterceptionConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub enabled_providers: Option<Vec<String>>,
    pub sandbox_tool_name: Option<String>,
}

const fn default_enabled() -> bool {
    true
}

impl Default for InterceptionConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            enabled_providers: None,
            sandbox_tool_name: None,
        }
    }
}

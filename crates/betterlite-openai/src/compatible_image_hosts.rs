pub mod credentials;
pub mod error;
pub mod options;
pub mod pricing;
pub mod reply;
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum Host {
    #[serde(rename = "aiml")]
    Aiml,
    #[serde(rename = "cometapi")]
    CometApi,
}

pub const AIML_DEFAULT_API_BASE: &str = "https://api.aimlapi.com";
pub const COMETAPI_DEFAULT_API_BASE: &str = "https://api.cometapi.com";

#[must_use]
pub const fn host_provider(host: Host) -> &'static str {
    match host {
        Host::Aiml => "aiml",
        Host::CometApi => "cometapi",
    }
}

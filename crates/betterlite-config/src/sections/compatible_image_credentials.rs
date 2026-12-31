#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
pub enum Host {
    #[serde(rename = "aiml")]
    Aiml,
    #[serde(rename = "cometapi")]
    CometApi,
}

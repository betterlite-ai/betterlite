use thiserror::Error;

// A session names its MCP servers as typed settings; one it cannot reach with this client stops the session.
#[derive(Debug, Error)]
pub enum McpLoopSetupError {
    #[error("the MCP runner requires a multi-thread Tokio runtime")]
    RuntimeFlavor,
    #[error("MCP server '{server}' has no server_url")]
    MissingUrl { server: String },
    #[error("MCP server '{server}' cannot use {feature} '{value}'")]
    Unsupported {
        server: String,
        feature: &'static str,
        value: String,
    },
    #[error("MCP server '{server}' has an invalid {feature}: {value}")]
    Invalid {
        server: String,
        feature: &'static str,
        value: String,
    },
    #[error("the tokenizer the MCP loop assembles streams with is unavailable")]
    Counter,
}

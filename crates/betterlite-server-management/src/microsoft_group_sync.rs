pub mod adapter;
pub mod decode;
pub mod defaults;
pub mod error;
pub mod service;
pub mod teams;

mod tests;

// MicrosoftSSOHandler.MAX_GRAPH_API_PAGES: one traversal reads at most this many pages before it stops
pub const MAX_GRAPH_API_PAGES: usize = 200;

// MicrosoftSSOHandler.GRAPH_API_RESPONSE_KEY: the raw callback response's key for the groups Graph returned (B1622)
pub const GRAPH_API_RESPONSE_KEY: &str = "graph_api_user_groups";

// the caller SSOAuthenticationHandler.create_litellm_team_from_sso_group records in its audit log
pub const SSO_HANDLER_KEY_ALIAS: &str = "litellm.MicrosoftSSOHandler";

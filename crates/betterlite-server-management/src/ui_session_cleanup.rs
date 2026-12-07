pub mod count;
pub mod delete;
pub mod error;
pub mod lock;
pub mod manager;
pub mod ports;
pub mod postgres;

mod tests;

// UI_SESSION_TOKEN_TEAM_ID and EXPIRED_UI_SESSION_KEY_CLEANUP_JOB_NAME
pub const UI_SESSION_TEAM_ID: &str = "litellm-dashboard";
pub const CLEANUP_JOB_NAME: &str = "litellm_expired_ui_session_key_cleanup_job";

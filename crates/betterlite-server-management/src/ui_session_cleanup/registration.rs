use crate::jobs::interval::JobNames;

// _initialize_expired_ui_session_key_cleanup_background_job logs these words around its enable variable
pub const CLEANUP_NAMES: JobNames = JobNames {
    flag: "expired_ui_session_key_cleanup_enabled",
    title: "Expired UI session key cleanup",
    label: "expired UI session key cleanup",
    variable: "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED",
};

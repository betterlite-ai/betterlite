use crate::jobs::interval::JobNames;

// the scheduler id APScheduler registers, distinct from the lock id litellm_key_rotation_job
pub const SCHEDULER_ID: &str = "key_rotation_job";

// proxy_server's KEY ROTATION block logs these words around LITELLM_KEY_ROTATION_ENABLED
pub const ROTATION_NAMES: JobNames = JobNames {
    flag: "key_rotation_enabled",
    title: "Key rotation",
    label: "key rotation",
    variable: "LITELLM_KEY_ROTATION_ENABLED",
};

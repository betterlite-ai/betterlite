use std::collections::BTreeMap;

use betterlite_config::sections::worker_options_reload::UvicornSettings;

pub(super) fn write_environment(
    environment: &mut BTreeMap<String, String>,
    settings: &UvicornSettings,
) {
    environment.insert("HOST".to_owned(), settings.host.clone());
    environment.insert("PORT".to_owned(), settings.port.to_string());
    for (name, value) in [
        ("KEEPALIVE_TIMEOUT", settings.timeout_keep_alive),
        (
            "TIMEOUT_WORKER_HEALTHCHECK",
            settings.timeout_worker_healthcheck,
        ),
        ("MAX_REQUESTS_BEFORE_RESTART", settings.limit_max_requests),
        (
            "MAX_REQUESTS_BEFORE_RESTART_JITTER",
            settings.limit_max_requests_jitter,
        ),
    ] {
        let resolved = value.map_or_else(String::new, |number| number.to_string());
        environment.insert(name.to_owned(), resolved);
    }
}

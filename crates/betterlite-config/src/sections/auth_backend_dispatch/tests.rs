#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_backend_dispatch::{AuthSwitch, Settings};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.auth_backend_dispatch)
}

fn loaded(source: &str) -> Settings {
    settings(source, &[]).unwrap()
}

#[test]
fn flags_default_false() {
    let defaults = loaded("general_settings: {}\n");
    assert_eq!(defaults.enable_jwt_auth, AuthSwitch(false));
    assert_eq!(defaults.enable_oauth2_auth, AuthSwitch(false));
    assert_eq!(defaults.enable_oauth2_proxy_auth, AuthSwitch(false));
    // an absent general_settings block is the same all-off configuration
    let empty = loaded("model_list: []\n");
    assert_eq!(empty, defaults);
}

#[test]
fn literal_true_enables() {
    let enabled = loaded(
        "general_settings:\n  enable_jwt_auth: true\n  enable_oauth2_auth: true\n  enable_oauth2_proxy_auth: true\n",
    );
    assert_eq!(enabled.enable_jwt_auth, AuthSwitch(true));
    assert_eq!(enabled.enable_oauth2_auth, AuthSwitch(true));
    assert_eq!(enabled.enable_oauth2_proxy_auth, AuthSwitch(true));
    // each switch is read on its own
    let jwt_only = loaded("general_settings:\n  enable_jwt_auth: true\n");
    assert_eq!(jwt_only.enable_jwt_auth, AuthSwitch(true));
    assert_eq!(jwt_only.enable_oauth2_auth, AuthSwitch(false));
    assert_eq!(jwt_only.enable_oauth2_proxy_auth, AuthSwitch(false));
}

#[test]
fn string_true_does_not_enable() {
    // `is True`: a string, a null or an explicit false keeps a switch off
    let quoted = loaded(
        "general_settings:\n  enable_jwt_auth: \"true\"\n  enable_oauth2_auth: null\n  enable_oauth2_proxy_auth: false\n",
    );
    assert_eq!(quoted.enable_jwt_auth, AuthSwitch(false));
    assert_eq!(quoted.enable_oauth2_auth, AuthSwitch(false));
    assert_eq!(quoted.enable_oauth2_proxy_auth, AuthSwitch(false));
    // a number is not the literal true either
    let numeric = loaded("general_settings:\n  enable_jwt_auth: 1\n");
    assert_eq!(numeric.enable_jwt_auth, AuthSwitch(false));
    // an environment reference is a string too, so it never turns a switch on even when the variable spells true
    let env_source = "general_settings:\n  enable_jwt_auth: os.environ/ENABLE_JWT_AUTH\n";
    let resolved = settings(env_source, &[("ENABLE_JWT_AUTH", "true")]).unwrap();
    assert_eq!(resolved.enable_jwt_auth, AuthSwitch(false));
}

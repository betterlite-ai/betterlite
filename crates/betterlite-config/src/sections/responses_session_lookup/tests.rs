#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::api::responses_session_history::{
    MAX_ATTEMPTS_ENV, RETRY_INTERVAL_ENV, SessionLookupSettings,
};
use crate::loader::{ConfigError, ConfigLoader};
use crate::types::Config;

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source)
}

fn settings(source: &str, variables: &[(&str, &str)]) -> SessionLookupSettings {
    load(source, variables)
        .expect("the config loads")
        .sections
        .responses_session_lookup
}

#[test]
fn lookup_defaults() {
    let defaults = settings("model_list: []", &[]);
    assert_eq!(
        defaults,
        SessionLookupSettings {
            max_attempts: 3_u64,
            retry_interval_seconds: 0.2_f64,
        }
    );
    assert_eq!(defaults, SessionLookupSettings::default());
}

#[test]
fn lookup_reads_the_process_environment() {
    let configured = settings(
        "model_list: []",
        &[(MAX_ATTEMPTS_ENV, "5"), (RETRY_INTERVAL_ENV, "0.5")],
    );
    assert_eq!(
        configured,
        SessionLookupSettings {
            max_attempts: 5_u64,
            retry_interval_seconds: 0.5_f64,
        }
    );
}

#[test]
fn lookup_ignores_environment_variables_in_the_file() {
    let configured = settings(
        "environment_variables:\n  RESPONSES_SESSION_LOOKUP_MAX_ATTEMPTS: \"9\"\n",
        &[],
    );
    assert_eq!(
        configured,
        SessionLookupSettings {
            max_attempts: 3_u64,
            retry_interval_seconds: 0.2_f64,
        }
    );
}

#[rstest]
#[case::attempts(MAX_ATTEMPTS_ENV)]
#[case::interval(RETRY_INTERVAL_ENV)]
fn lookup_refuses_a_bad_number(#[case] variable: &str) {
    let error =
        load("model_list: []", &[(variable, "bad")]).expect_err("the bad number fails the load");
    assert!(error.to_string().contains(variable));
    let ConfigError::Environment { source } = &error else {
        panic!("a bad lookup number is an environment error, got {error:?}");
    };
    assert_eq!(
        source,
        &EnvError::Number {
            name: variable.to_owned(),
        }
    );
}

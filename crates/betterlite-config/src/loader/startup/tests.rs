#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use secrecy::ExposeSecret as _;
use tracing::subscriber::with_default;

use super::{FoldedEnvironment, folded_environment_name, load_config, log_config_error};
use crate::loader::{ConfigError, EnvironmentLookup as _};
use crate::sections::chatgpt_token_store::home::HomeEnvironment;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_load_thread_failure_is_logged_with_its_category() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    with_default(subscriber, || {
        log_config_error(
            &ConfigError::LoadThread {
                source: io::Error::other("thread limit reached"),
            },
            Path::new("config.yaml"),
        );
    });
    let output = String::from_utf8(
        captured
            .0
            .lock()
            .expect("capture mutex should not be poisoned")
            .clone(),
    )
    .expect("captured log output should be UTF-8");
    assert!(output.contains("failed to load configuration"));
    assert!(output.contains("category=\"load_thread\""));
    assert!(output.contains("config.yaml"));
}

#[test]
fn a_queried_name_is_upper_cased_where_os_environ_ignores_case() {
    assert_eq!(
        folded_environment_name("Openai_Api_Key", true).into_owned(),
        "OPENAI_API_KEY"
    );
}

#[test]
fn a_queried_name_keeps_its_case_where_os_environ_matches_exactly() {
    assert_eq!(
        folded_environment_name("Openai_Api_Key", false).into_owned(),
        "Openai_Api_Key"
    );
}

#[cfg(not(windows))]
#[test]
fn a_reference_in_another_case_does_not_resolve_where_os_environ_matches_exactly() {
    let environment = FoldedEnvironment(HomeEnvironment {
        variables: BTreeMap::from([("OPENAI_API_KEY".to_owned(), "value".to_owned())]),
        home: None,
    });

    assert_eq!(environment.lookup("openai_api_key"), None);
    assert_eq!(
        environment.lookup("OPENAI_API_KEY"),
        Some("value".to_owned())
    );
}

#[cfg(windows)]
#[test]
fn a_reference_in_another_case_resolves_where_os_environ_ignores_case() {
    let environment = FoldedEnvironment(HomeEnvironment {
        variables: BTreeMap::from([("OPENAI_API_KEY".to_owned(), "value".to_owned())]),
        home: None,
    });

    assert_eq!(
        environment.lookup("openai_api_key"),
        Some("value".to_owned())
    );
}

#[test]
fn the_system_home_is_forwarded_to_the_environment() {
    assert_eq!(
        FoldedEnvironment(HomeEnvironment {
            variables: BTreeMap::new(),
            home: Some(PathBuf::from("/home/tester")),
        })
        .system_home(),
        Some(PathBuf::from("/home/tester")),
    );
    assert_eq!(
        FoldedEnvironment(HomeEnvironment {
            variables: BTreeMap::new(),
            home: None,
        })
        .system_home(),
        None,
    );
}

#[test]
fn load_config_resolves_an_environment_reference() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let path = directory.path().join("config.yaml");
    fs::write(
        &path,
        "general_settings:\n  master_key: os.environ/OPENAI_API_KEY\n",
    )
    .expect("the config file is written");

    let config = load_config(
        &path,
        BTreeMap::from([("OPENAI_API_KEY".to_owned(), "environment-master".to_owned())]),
    )
    .expect("the reference resolves through the environment");
    let master_key = config
        .general_settings
        .master_key
        .expect("a resolved master key");

    assert_eq!(master_key.expose_secret(), "environment-master");
}

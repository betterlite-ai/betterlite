use std::collections::BTreeMap;
use std::io::{self, Write};

use betterlite_auth::master_key_boot::counting::with_stored_secrets_counted;
use betterlite_auth::master_key_boot::enforce::{
    BootReporter, OverrideWarning, enforce_boot_verdict,
};
use betterlite_auth::master_key_boot::refusal::{MASTER_KEY_ENV_VAR, OVERRIDE_ENV_VAR};
use betterlite_auth::master_key_boot::stderr::announce_on_stderr;
use betterlite_auth::master_key_boot::verdict::{
    BootInput, DatabaseState, MASTER_KEY_SETTING, OVERRIDE_SETTING, OverrideFlags, boot_verdict,
};
use betterlite_config::types::Config;
use betterlite_db::database_reencryption::SALT_KEY_ENV_VAR;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::SecretString;

use super::DATABASE_URL;
use super::Runner;
use crate::lifespan::error::LifespanError;
use crate::startup_checks::presence::DatabasePresence;

pub(super) async fn run(
    runner: &mut Runner<'_>,
    config_path: Option<&str>,
) -> Result<(), LifespanError> {
    let environment_master_key = master_key_from_environment(&runner.inputs.environment);
    let (master_key, master_key_in_general_settings) = match runner
        .inputs
        .config
        .document
        .general_settings
        .get(MASTER_KEY_SETTING)
    {
        Some(_) => (
            runner.inputs.config.general_settings.master_key.clone(),
            true,
        ),
        None => (environment_master_key.clone(), false),
    };
    let input = BootInput {
        master_key,
        environment_master_key,
        master_key_in_general_settings,
        config_file_path: config_path.map(str::to_owned),
        override_flags: OverrideFlags {
            env_is_on: override_from_environment(&runner.inputs.environment),
            setting_is_on: override_from_settings(&runner.inputs.config),
        },
        database: DatabaseState {
            salt_key_is_set: runner.inputs.environment.contains_key(SALT_KEY_ENV_VAR),
            configured: runner.inputs.environment.contains_key(DATABASE_URL),
        },
    };
    let verdict = boot_verdict(input);
    let counted = match runner.inputs.stored_secret_counter.as_ref() {
        Some(counter) => with_stored_secrets_counted(verdict, counter.as_ref()).await,
        None => verdict,
    };
    let mut reporter = StderrReporter {
        output: &mut *runner.inputs.output,
        stderr: &mut *runner.inputs.stderr,
    };
    enforce_boot_verdict(&counted, &mut reporter)?;
    Ok(())
}

struct StderrReporter<'output> {
    output: &'output mut dyn Write,
    stderr: &'output mut dyn Write,
}

impl BootReporter for StderrReporter<'_> {
    fn warn(&mut self, warning: OverrideWarning) {
        tracing::warn!("{}", warning.message);
    }

    fn announce(&mut self, message: &str) -> io::Result<()> {
        announce_on_stderr(message, self.output, self.stderr)
    }
}

fn master_key_from_environment(environment: &BTreeMap<String, String>) -> Option<SecretString> {
    let raw = environment.get(MASTER_KEY_ENV_VAR)?;
    // get_secret_str turns a "true"/"false" value into a bool and then reports it as unset
    if text_to_bool(raw).is_some() {
        return None;
    }
    Some(SecretString::from(raw.clone()))
}

fn override_from_environment(environment: &BTreeMap<String, String>) -> bool {
    environment
        .get(OVERRIDE_ENV_VAR)
        .map(String::as_str)
        .and_then(text_to_bool)
        == Some(true)
}

fn override_from_settings(config: &Config) -> bool {
    matches!(
        config.document.general_settings.get(OVERRIDE_SETTING),
        Some(ConfigValue::Bool(true))
    )
}

pub(super) const fn database_presence(database: bool) -> DatabasePresence {
    if database {
        DatabasePresence::Present
    } else {
        DatabasePresence::Absent
    }
}

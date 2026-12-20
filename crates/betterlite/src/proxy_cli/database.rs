use std::collections::BTreeMap;
use std::fmt::Display;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::database_startup::startup::{StartupSettings, StartupSwitch};
use betterlite_config::sections::database_urls::Settings as DatabaseSettings;
use betterlite_config::types::Config;
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_db::database_url_policy::flag::{FlagValue, token_auth_flag_enabled};
use betterlite_db::database_urls::settings::{
    AZURE_POSTGRESQL_AUTH_ENV_VAR, DISABLE_PREPARED_ENV_VAR, IAM_TOKEN_DB_AUTH_ENV_VAR,
};
use betterlite_db::migration_recovery::{V2_RESOLVER_ENV_VAR, resolve_v2_migration_resolver};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::secrets::production_secret_lookup;
use betterlite_server_ops::database_startup::native::NativeStartup;
use betterlite_server_ops::database_startup::serving::StartupDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

use super::args::Cli;
use super::deps::ports::PortError;
use super::deps::{CliParts, Ports};
use super::error::RunError;
use super::style::YELLOW;
use crate::lifespan::config_source;
use crate::lifespan::error::LifespanError;
use crate::terminal_styling::{color, supports_color};

mod url;

use url::{check_schemes, existing, rewrite_urls};

const V2_DEPRECATED: &str = "LiteLLM Proxy: --use_v2_migration_resolver is deprecated and has no effect, because the v2 migration resolver is now the default. You can safely remove it. To opt back into the legacy v1 resolver, pass --use_legacy_migration_resolver.";
const LEGACY_RESOLVER: &str = "LiteLLM Proxy: Using the legacy (v1) migration resolver. It performs the diff-and-force recovery that can cause schema thrashing during rolling deploys where two LiteLLM versions contend for the same DB.";

pub(crate) struct DatabaseSetup {
    pub(crate) config: Config,
    pub(crate) tasks: JoinSet<()>,
}

pub(crate) async fn run(
    cli: &Cli,
    environment: &mut BTreeMap<String, String>,
    ports: &Ports<'_>,
) -> Result<DatabaseSetup, RunError> {
    prepare_environment(cli, environment, ports.parts).await?;
    let secrets = production_secret_lookup(environment);
    let (config, mut settings) = if let Some(path) = cli.config.as_deref() {
        match config_source::load(path, environment, &secrets).await {
            Ok(loaded) => {
                let urls = loaded.sections.database_urls.clone();
                (loaded, urls)
            }
            Err(LifespanError::ConfigFile { .. }) => {
                ports.io.config_failed.store(true, Ordering::Relaxed);
                return Err(RunError::Reported { exit_code: 1 });
            }
            Err(error) => return Err(RunError::from(error)),
        }
    } else {
        let empty = ConfigLoader {
            lookup: environment.clone(),
        }
        .load("")
        .map_err(failure)?;
        (empty, DatabaseSettings::default())
    };
    apply_writer_url(&secrets, &settings, environment)?;
    let mut tasks = JoinSet::new();
    let database_configured = ["DATABASE_URL", "DIRECT_URL"]
        .iter()
        .any(|name| existing(environment, name).is_some());
    if database_configured {
        check_schemes(environment, ports)?;
        let env_disabled = env_flag(environment, DISABLE_PREPARED_ENV_VAR)?;
        settings.disable_prepared_statements = settings.disable_prepared_statements || env_disabled;
        rewrite_urls(&settings, environment)?;
        let startup = startup_settings(cli, &config, environment);
        let database = build_database(&startup, ports.parts)?;
        tasks = migrate(cli, &startup, database, environment, ports).await?;
    }
    Ok(DatabaseSetup { config, tasks })
}

async fn prepare_environment(
    cli: &Cli,
    environment: &mut BTreeMap<String, String>,
    parts: &CliParts,
) -> Result<(), RunError> {
    let toggles = TokenToggles {
        iam_token_db_auth: cli.iam_token_db_auth > 0
            || env_flag(environment, IAM_TOKEN_DB_AUTH_ENV_VAR)?,
        azure_postgresql_auth: cli.azure_postgresql_auth > 0
            || env_flag(environment, AZURE_POSTGRESQL_AUTH_ENV_VAR)?,
    };
    for (enabled, name) in [
        (toggles.iam_token_db_auth, IAM_TOKEN_DB_AUTH_ENV_VAR),
        (toggles.azure_postgresql_auth, AZURE_POSTGRESQL_AUTH_ENV_VAR),
    ] {
        if enabled {
            environment.insert(name.to_owned(), "True".to_owned());
        }
    }
    if toggles.iam_token_db_auth || toggles.azure_postgresql_auth {
        apply_tokens(environment, toggles, parts).await?;
    }
    if environment
        .get("USE_AWS_KMS")
        .is_some_and(|value| value == "True")
    {
        let decryptor = parts.kms.as_deref().ok_or(RunError::Unavailable {
            feature: "USE_AWS_KMS",
        })?;
        let decrypted = decryptor.decrypt(environment).await?;
        environment.extend(decrypted);
    }
    Ok(())
}

async fn apply_tokens(
    environment: &mut BTreeMap<String, String>,
    toggles: TokenToggles,
    parts: &CliParts,
) -> Result<(), RunError> {
    let applier = Arc::clone(parts.tokens.as_ref().ok_or(RunError::Unavailable {
        feature: "database token authentication",
    })?);
    let mut prepared = environment.clone();
    let mut appliers = JoinSet::new();
    appliers.spawn_blocking(move || {
        applier.apply(&mut prepared, toggles)?;
        Ok::<_, PortError>(prepared)
    });
    *environment = appliers
        .join_next()
        .await
        .ok_or_else(|| failure("the database token task returned no result"))???;
    Ok(())
}

fn env_flag(environment: &BTreeMap<String, String>, name: &str) -> Result<bool, RunError> {
    let value = environment
        .get(name)
        .map(|text| FlagValue::Text(text.clone()));
    token_auth_flag_enabled(value.as_ref(), name).map_err(failure)
}

fn apply_writer_url(
    secrets: &SecretLookup,
    settings: &DatabaseSettings,
    environment: &mut BTreeMap<String, String>,
) -> Result<(), RunError> {
    if let Some(url) = settings
        .cli_writer_url(environment, secrets)
        .map_err(failure)?
        && !url.expose_secret().is_empty()
    {
        environment.insert("DATABASE_URL".to_owned(), url.expose_secret().to_owned());
    }
    Ok(())
}

fn startup_settings(
    cli: &Cli,
    config: &Config,
    environment: &BTreeMap<String, String>,
) -> StartupSettings {
    let mut settings = StartupSettings::from_config(config);
    settings.database_url = existing(environment, "DATABASE_URL").map(SecretString::from);
    settings.direct_url = existing(environment, "DIRECT_URL").map(SecretString::from);
    let use_v2 = resolve_v2_migration_resolver(
        cli.use_legacy_migration_resolver > 0,
        environment.get(V2_RESOLVER_ENV_VAR).map(String::as_str),
    );
    settings.use_v2_migration_resolver = StartupSwitch(use_v2);
    settings.use_prisma_db_push =
        StartupSwitch(settings.use_prisma_db_push.0 || cli.use_prisma_db_push > 0);
    settings
}

fn build_database(
    settings: &StartupSettings,
    parts: &CliParts,
) -> Result<Arc<dyn StartupDatabase>, RunError> {
    if let Some(factory) = &parts.database {
        return factory.build(settings.clone()).map_err(RunError::from);
    }
    let native = NativeStartup::packaged(settings.clone()).map_err(failure)?;
    Ok(Arc::new(native))
}

async fn migrate(
    cli: &Cli,
    settings: &StartupSettings,
    database: Arc<dyn StartupDatabase>,
    environment: &BTreeMap<String, String>,
    ports: &Ports<'_>,
) -> Result<JoinSet<()>, RunError> {
    if !settings.updates_enabled.0 {
        let _checked = database.check().await;
        return Ok(JoinSet::new());
    }
    notices(cli, settings, environment, ports)?;
    if let Err(error) = database.migrate().await {
        return Err(RunError::database_migration(&error, environment, ports.io)?);
    }
    if cli.skip_server_startup == 0 {
        let mut tasks = JoinSet::new();
        let background = Arc::clone(&database);
        tasks.spawn(async move {
            background.build_indexes().await;
        });
        return Ok(tasks);
    }
    if !database.build_indexes().await {
        return Err(RunError::setup_failed(environment, ports.io)?);
    }
    Ok(JoinSet::new())
}

fn notices(
    cli: &Cli,
    settings: &StartupSettings,
    environment: &BTreeMap<String, String>,
    ports: &Ports<'_>,
) -> Result<(), RunError> {
    if cli.use_v2_migration_resolver > 0 && settings.use_v2_migration_resolver.0 {
        let line = color(YELLOW, V2_DEPRECATED, supports_color(environment));
        writeln!(&mut ports.io.output.clone(), "{line}")?;
    }
    if !settings.use_v2_migration_resolver.0 {
        let line = color(YELLOW, LEGACY_RESOLVER, supports_color(environment));
        writeln!(&mut ports.io.output.clone(), "{line}")?;
    }
    Ok(())
}

fn failure<Error>(error: Error) -> RunError
where
    Error: Display,
{
    RunError::Failure {
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use betterlite_config::sections::database_urls::Settings;
    use betterlite_secret_managers::secret_lookup::SecretLookup;
    use secrecy::SecretString;

    use super::apply_writer_url;

    #[test]
    fn apply_writer_url_resolves_the_config_url_through_the_lookup() {
        let settings = Settings {
            config_url: Some(SecretString::from("os.environ/DB_REF")),
            ..Settings::default()
        };
        let mut environment =
            BTreeMap::from([("DB_REF".to_owned(), "postgresql://vault/db".to_owned())]);
        apply_writer_url(
            &SecretLookup::environment_only(),
            &settings,
            &mut environment,
        )
        .expect("the writer URL resolves");
        assert_eq!(
            environment.get("DATABASE_URL").map(String::as_str),
            Some("postgresql://vault/db")
        );
    }
}
